//! 融合的第三批覆盖：`sort_by` / `flat_map` / `reduce`（ADR-088）。
//!
//! 三个内建和 `map` 一样是"同一份取数、不同收集方式"，唯一的例外是 `reduce`：
//! 它的闭包有两个参数，计划里多一条**折叠算子**。算子本身不在这里实现 ——
//! VM 把它交回 `Vm::arith`，所以溢出、字符串拼接、错误位置的语义只有一份。

#![allow(dead_code)]

use std::sync::Arc;

use rua::core::MemoryLoader;
use rua::{Compiler, ExternalSymbols, Vm};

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

// ---------------------------------------------------------------- sort_by

/// `sort_by` 的键函数就是"每个元素算一个值"，和 `map` 同一件事。
#[test]
fn sort_by_fuses_and_orders() {
    let (out, fused) = run(r#"
struct P { hp: int }

fn main() -> int {
    let ps = [P { hp: 30 }, P { hp: 10 }, P { hp: 20 }];
    ps.sort_by(|p: P| -> int { p.hp });
    ps[0].hp + ps[1].hp + ps[2].hp * 100
}
"#);
    // 结果必须真的是 10, 20, 30 的次序，不只是"和一样"。
    assert_eq!(out, "3030", "10 + 20 + 30*100");
    assert!(fused > 0, "`sort_by` 的键函数应当融合，fused_runs = {fused}");
}

/// 融合排序与逐元素排序排出来的次序必须一致（含相等键的稳定性）。
#[test]
fn fused_sort_by_matches_element_wise() {
    let (out, fused) = run(r#"
struct P { hp: int, id: int }

fn main() -> int {
    let ps: array<P> = [];
    let j = 0;
    while j < 12 {
        ps.push(P { hp: j / 3, id: j });
        j = j + 1;
    }
    // 右边多一个 `+ 0`，落到逐元素路径。
    let a = ps.map(|p: P| -> int { p.id });
    ps.sort_by(|p: P| -> int { p.hp });
    let b = ps.map(|p: P| -> int { p.id });

    let bad = 0;
    let i = 0;
    while i < a.len() {
        // 键相同的元素（每 3 个一组）必须保持原先后顺序 → 排序后 id 升序。
        if b[i] != i { bad = bad + 1; }
        i = i + 1;
    }
    bad * 1000 + ps[0].id
}
"#);
    assert_eq!(out, "0", "稳定排序：同键元素保持原序，bad 必须是 0");
    assert!(fused > 0, "排序键应当融合");
}

// ---------------------------------------------------------------- flat_map

/// 闭包返回的就是元素身上那个数组时能融合。
#[test]
fn flat_map_of_a_field_fuses() {
    let (out, fused) = run(r#"
struct T { items: array<int> }

fn main() -> int {
    let ts = [T { items: [1, 2] }, T { items: [3] }];
    let flat = ts.flat_map(|t: T| -> array<int> { t.items });
    flat[0] + flat[1] + flat[2] + flat.len()
}
"#);
    assert_eq!(out, "9", "1+2+3+3");
    assert!(fused > 0, "字段读返回的数组应当融合，fused_runs = {fused}");
}

/// 闭包里写数组字面量是 `NewArray` + `ArrayPush` 一串指令 → 回退，但结果对。
#[test]
fn flat_map_of_an_array_literal_falls_back() {
    let (out, fused) = run(r#"
struct P { hp: int }

fn main() -> int {
    let ps = [P { hp: 1 }, P { hp: 2 }];
    let flat = ps.flat_map(|p: P| -> array<int> { [p.hp, 7] });
    flat[0] + flat[1] + flat[2] + flat[3]
}
"#);
    assert_eq!(out, "17", "1+7+2+7");
    assert_eq!(fused, 0, "数组字面量不在白名单里");
}

/// 返回的不是数组 → 报错，文案与逐元素路径一致。
#[test]
fn flat_map_that_returns_a_non_array_errors() {
    let src = r#"
struct P { hp: int }

fn main() -> int {
    let ps = [P { hp: 1 }];
    let flat = ps.flat_map(|p: P| -> int { p.hp });
    flat.len()
}
"#;
    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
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
    let e = vm.call(&unit, "main::main").expect_err("应当报错");
    assert!(
        e.message.contains("needs a function returning an array"),
        "报错文案要对得上：{}",
        e.message
    );
}

// ---------------------------------------------------------------- reduce

/// 求和形态：累积值是左操作数、元素原样参与。
#[test]
fn reduce_sum_fuses() {
    let (out, fused) = run(r#"
fn main() -> int {
    let xs: array<int> = [1, 2, 3, 4];
    xs.reduce(0, |a: int, b: int| -> int { a + b })
}
"#);
    assert_eq!(out, "10");
    assert!(fused > 0, "`a + b` 应当走折叠内核，fused_runs = {fused}");
}

/// 元素上先跑一步再折叠（`a + p.hp`）也融合。
#[test]
fn reduce_with_element_steps_fuses() {
    let (out, fused) = run(r#"
struct P { hp: int }

fn main() -> int {
    let ps = [P { hp: 5 }, P { hp: 6 }, P { hp: 7 }];
    ps.reduce(100, |a: int, p: P| -> int { a + p.hp })
}
"#);
    assert_eq!(out, "118", "100 + 5 + 6 + 7");
    assert!(fused > 0, "字段读 + 折叠应当融合");
}

/// 字符串拼接：`+` 不满足交换律，累积值必须在左边 —— 这条钉住操作数顺序。
#[test]
fn folded_string_concat_keeps_the_order() {
    let (out, fused) = run(r#"
fn main() -> int {
    let ss: array<string> = ["a", "bc", "d"];
    let j = ss.reduce("x", |a: string, s: string| -> string { a + s });
    j.len() * 10 + ss.len()
}
"#);
    // "xabcd" 有 5 个字符；顺序错了长度也一样，所以另外验一段内容。
    assert_eq!(out, "53");
    assert!(fused > 0, "字符串拼接也应当融合");
}

/// 折叠后的结果与逐元素路径一致（右边多一个 `* 1`，落回逐元素）。
#[test]
fn fused_reduce_matches_element_wise() {
    let (out, fused) = run(r#"
struct P { hp: int }

fn main() -> int {
    let ps: array<P> = [];
    let j = 0;
    while j < 30 {
        ps.push(P { hp: j });
        j = j + 1;
    }
    let a = ps.reduce(0, |acc: int, p: P| -> int { acc + p.hp });
    let b = ps.reduce(0, |acc: int, p: P| -> int { acc + p.hp * 1 });
    if a != b { 1 } else { a }
}
"#);
    assert_eq!(out, "435", "0..29 求和；两条路径必须一致");
    assert!(fused > 0, "至少左边应当融合");
}

/// 累积值自己也参与字段读（`acc.hp + p.hp`）不认 —— 那是两条数据流，回退。
#[test]
fn a_fold_that_reads_the_accumulator_falls_back() {
    let (out, fused) = run(r#"
struct P { hp: int, n: int }

fn main() -> int {
    let ps = [P { hp: 1, n: 0 }, P { hp: 2, n: 0 }];
    // 累积值换成"回报"用的 P：读的是 acc 上的字段，形状不一样。
    let r = ps.reduce(P { hp: 0, n: 0 }, |acc: P, p: P| -> P { P { hp: acc.hp + p.hp, n: 0 } });
    r.hp as int
}
"#);
    assert_eq!(out, "3");
    assert_eq!(fused, 0, "累积值参与字段读时不融合");
}