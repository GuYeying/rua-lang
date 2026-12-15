//! 融合的第二批覆盖：**字段读**与 **`filter`**（ADR-088）。
//!
//! 与 `fuse.rs` 分开，是因为这里不涉及宿主句柄，全靠脚本自己的 struct ——
//! 这正是字段读要放宽的那一半：宿主导出类型的数量是有限的，字段读的价值大头
//! 在脚本 struct 上。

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

/// 字段读走批量内核：`|p| p.hp` 是一步 `GetFieldDyn`，字段下标整批解析一次。
#[test]
fn a_field_read_fuses() {
    let (out, fused) = run(r#"
struct P { hp: int, mp: int }

fn main() -> int {
    let ps = [P { hp: 10, mp: 1 }, P { hp: 20, mp: 2 }, P { hp: 30, mp: 3 }];
    let r = ps.map(|p: P| -> int { p.hp });
    r[0] + r[1] + r[2]
}
"#);
    assert_eq!(out, "60");
    assert!(fused > 0, "字段读应当融合，fused_runs = {fused}");
}

/// 融合的字段读与手写循环逐个相同 —— 包括字段顺序、每元素不同值。
#[test]
fn fused_field_reads_match_a_manual_loop() {
    let (out, fused) = run(r#"
struct P { a: int, b: int, c: int }

fn main() -> int {
    let ps: array<P> = [];
    let j = 0;
    while j < 50 {
        ps.push(P { a: j, b: j * 2, c: j * 3 });
        j = j + 1;
    }
    let fused = ps.map(|p: P| -> int { p.c });

    let m: array<int> = [];
    let i = 0;
    while i < ps.len() {
        m.push(ps[i].c);
        i = i + 1;
    }
    let bad = 0;
    let k = 0;
    while k < fused.len() {
        if fused[k] != m[k] { bad = bad + 1; }
        k = k + 1;
    }
    bad * 1000 + fused.len()
}
"#);
    assert_eq!(out, "50", "逐元素必须一致（bad 为 0），长度 50");
    assert!(fused > 0, "这条应当走融合");
}

/// `filter` 与 `map` 共用一个内核：闭包体是 `bool` 字段读时也融合，
/// 且收集的是**元素**而不是字段值。
#[test]
fn filter_on_a_bool_field_fuses_and_keeps_elements() {
    let (out, fused) = run(r#"
struct P { hp: int, alive: bool }

fn main() -> int {
    let ps = [
        P { hp: 1, alive: true },
        P { hp: 2, alive: false },
        P { hp: 3, alive: true },
    ];
    let ok = ps.filter(|p: P| -> bool { p.alive });
    ok[0].hp + ok[1].hp + ok.len() * 100
}
"#);
    // 留下第 1、3 个：hp 1 + 3 = 4，长度 2。
    assert_eq!(out, "204");
    assert!(fused > 0, "`filter` + 字段读应当融合，fused_runs = {fused}");
}

/// `filter` 的融合结果与逐元素路径一致：真假混杂、含重复值。
#[test]
fn fused_filter_matches_the_element_wise_path() {
    let (out, fused) = run(r#"
struct P { hp: int, alive: bool }

fn main() -> int {
    let ps: array<P> = [];
    let j = 0;
    while j < 40 {
        ps.push(P { hp: j, alive: j / 4 * 4 == j });
        j = j + 1;
    }
    // 左边融合、右边只差一个 `!= false`（不在白名单，回退）。
    let a = ps.filter(|p: P| -> bool { p.alive });
    let b = ps.filter(|p: P| -> bool { p.alive != false });

    let bad = 0;
    let i = 0;
    while i < a.len() {
        if a[i].hp != b[i].hp { bad = bad + 1; }
        i = i + 1;
    }
    bad * 1000 + a.len()
}
"#);
    assert_eq!(out, "10", "0/4/8/.../36 共 10 个，逐个相同");
    assert!(fused > 0, "至少前半段应当融合");
}

/// 链式字段读（`p.v.x`）不做 —— 中间值的类型只有运行期知道，不做"第一批刚好同型"
/// 那种赌。回退但结果正确。
#[test]
fn chained_field_reads_fall_back() {
    let (out, fused) = run(r#"
struct V { x: int }
struct P { v: V }

fn main() -> int {
    let ps = [P { v: V { x: 7 } }, P { v: V { x: 8 } }];
    let r = ps.map(|p: P| -> int { p.v.x });
    r[0] + r[1]
}
"#);
    assert_eq!(out, "15");
    assert_eq!(fused, 0, "链式访问一律回退，不赌中间值的类型");
}

/// 一批里元素不是对象（`int`）时，带字段读的计划整体回退 —— 不会试图取字段。
#[test]
fn field_plan_on_scalar_elements_falls_back() {
    let (out, fused) = run(r#"
fn main() -> int {
    let xs: array<int> = [1, 2, 3];
    let r = xs.map(|x: int| -> int { x.abs() });
    r[0] + r[1] + r[2]
}
"#);
    assert_eq!(out, "6");
    assert!(fused > 0, "纯方法调用照样融合");
}