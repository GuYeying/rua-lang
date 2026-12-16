//! `column.update(...)`：列的就地字段更新（ADR-094）。
//!
//! 这一组测试盯六件事：
//!
//! 1. **就地内核算得对**：常量重置、捕获减血、复合赋值（`p.hp -= d`）、乘法。
//! 2. **写回的是列**：`update` 之后 `to_array()` / `map(|p| p.hp)` 能看到新值，
//!    别的字段不受影响。
//! 3. **批量条件分支**：`if / else / else-if`、连续 `if`、`match` 字面量臂、
//!    字段-字段比较、bool 字段与 `!` 都在列内核里按行判、只改命中的行。
//! 4. **快路径真的走了**（`fused_runs` 加一），而闭包形状认不出时
//!    **回退照样写回**（`fused_runs == 0`、结果对）—— 这是"能写什么不取决于形状"。
//! 5. **算术语义与逐行解释同一份**：溢出 / 除零照样报错，不是静默回绕。
//! 6. 静态面：`update` 要一个函数实参，非函数在分析期就拦。

#![allow(dead_code)]

use std::sync::Arc;

use rua::core::MemoryLoader;
use rua::{Compiler, ExternalSymbols, Vm};

/// 跑一段脚本，返回 `(main 的返回值, 融合次数)`。
fn run(src: &str) -> (String, usize) {
    let (unit, mut vm) = compile_and_vm(src);
    let v = vm.call(&unit, "main::main").expect("运行不该失败");
    (vm.display_value(&v), vm.fused_runs)
}

/// 跑一段应当运行期报错的脚本，返回错误信息。
fn run_err(src: &str) -> String {
    let (unit, mut vm) = compile_and_vm(src);
    vm.call(&unit, "main::main")
        .expect_err("这条该在运行期报错")
        .message
}

fn compile_and_vm(src: &str) -> (Arc<rua::bytecode::Unit>, Vm) {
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
    (unit, vm)
}

/// 分析阶段的报错（用于"该报错的地方确实报错"）。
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

// ---------------------------------------------------------------- 就地内核

/// 常量重置：`p.hp = 100`。
#[test]
fn update_assigns_a_constant_to_every_row() {
    let (out, fused) = run(
        r#"
struct P { hp: int, mp: int }

fn main() -> int {
    let c: column<P> = [P { hp: 1, mp: 7 }, P { hp: 2, mp: 8 }, P { hp: 3, mp: 9 }].to_column();
    c.update(|p: P| { p.hp = 100 });
    let xs = c.map(|p: P| -> int { p.hp });
    xs[0] + xs[1] + xs[2]
}
"#,
    );
    assert_eq!(out, "300");
    assert!(fused >= 1, "常量重置该走列就地内核，fused_runs = {fused}");
}

/// 捕获减血：`p.hp = p.hp - d`。`d` 在整批里恒定。
#[test]
fn update_subtracts_a_captured_value() {
    let (out, fused) = run(
        r#"
struct P { hp: int }

fn main() -> int {
    let d = 10;
    let c: column<P> = [P { hp: 30 }, P { hp: 20 }, P { hp: 10 }].to_column();
    c.update(|p: P| { p.hp = p.hp - d });
    let xs = c.map(|p: P| -> int { p.hp });
    xs[0] * 100 + xs[1] * 10 + xs[2]
}
"#,
    );
    assert_eq!(out, "2100", "应变成 [20, 10, 0]");
    assert!(fused >= 1, "捕获减血该走列就地内核，fused_runs = {fused}");
}

/// 复合赋值脱糖成同一个形状：`p.hp -= d`。
#[test]
fn update_compound_assignment_is_the_same_shape() {
    let (out, fused) = run(
        r#"
struct P { hp: int }

fn main() -> int {
    let d = 5;
    let c: column<P> = [P { hp: 20 }, P { hp: 15 }].to_column();
    c.update(|p: P| { p.hp -= d });
    let xs = c.map(|p: P| -> int { p.hp });
    xs[0] * 10 + xs[1]
}
"#,
    );
    assert_eq!(out, "160", "应变成 [15, 10]");
    assert!(fused >= 1, "`-=` 脱糖后该走列就地内核，fused_runs = {fused}");
}

/// 赋值右边直接是捕获：`p.hp = d`（整批同一个值）。
#[test]
fn update_assigns_a_captured_value() {
    let (out, fused) = run(
        r#"
struct P { hp: int }

fn main() -> int {
    let d = 42;
    let c: column<P> = [P { hp: 1 }, P { hp: 2 }].to_column();
    c.update(|p: P| { p.hp = d });
    let xs = c.map(|p: P| -> int { p.hp });
    xs[0] * 100 + xs[1]
}
"#,
    );
    assert_eq!(out, "4242", "两行都该被赋成 42");
    assert!(fused >= 1, "`p.hp = d` 该走列就地内核，fused_runs = {fused}");
}

/// 乘法 + 只动这一个字段：别的列保持原值。
#[test]
fn update_leaves_other_fields_alone() {
    let (out, fused) = run(
        r#"
struct P { hp: int, mp: int }

fn main() -> int {
    let c: column<P> = [P { hp: 5, mp: 1 }, P { hp: 6, mp: 2 }].to_column();
    c.update(|p: P| { p.hp = p.hp * 3 });
    let xs = c.map(|p: P| -> int { p.hp });
    let ps = c.to_array();
    if ps[0].mp != 1 { return -1; }
    if ps[1].mp != 2 { return -2; }
    xs[0] * 10 + xs[1]
}
"#,
    );
    assert_eq!(out, "168", "hp 应变成 [15, 18]，mp 不动");
    assert!(fused >= 1, "乘法更新该走列就地内核，fused_runs = {fused}");
}

/// 连续多次更新：重置 → 减血 → 再减，列里的值一路累加。
#[test]
fn a_sequence_of_updates_stacks_up() {
    let (out, fused) = run(
        r#"
struct P { hp: int }

fn main() -> int {
    let d = 7;
    let c: column<P> = [P { hp: 1 }, P { hp: 2 }, P { hp: 3 }].to_column();
    c.update(|p: P| { p.hp = 100 });
    c.update(|p: P| { p.hp = p.hp - d });
    c.update(|p: P| { p.hp -= 3 });
    let ps = c.to_array();
    ps[0].hp + ps[1].hp + ps[2].hp
}
"#,
    );
    assert_eq!(out, "270", "每行 100 - 7 - 3 = 90，三行 270");
    assert!(fused >= 3, "三次更新都该命中内核，fused_runs = {fused}");
}

/// 一次 `update` 里写多个字段（无条件多步）：两步都整列执行。
#[test]
fn update_assigns_multiple_fields_in_one_call() {
    let (out, fused) = run(
        r#"
struct P { hp: int, mp: int }

fn main() -> int {
    let c: column<P> = [P { hp: 1, mp: 2 }, P { hp: 3, mp: 4 }].to_column();
    c.update(|p: P| {
        p.hp = 100;
        p.mp = 50;
    });
    let ps = c.to_array();
    ps[0].hp + ps[0].mp + ps[1].hp + ps[1].mp
}
"#,
    );
    assert_eq!(out, "300", "两行都应变成 hp=100, mp=50");
    assert!(fused >= 1, "一次 update 里多步写多个字段该走列内核，fused_runs = {fused}");
}

// ---------------------------------------------------------------- 条件分支（列内核）

/// 单 if：只有命中的行被减血，不命中的行原样保留。
#[test]
fn update_branch_subtracts_only_matching_rows() {
    let (out, fused) = run(
        r#"
struct P { hp: int }

fn main() -> int {
    let c: column<P> = [P { hp: 10 }, P { hp: 20 }, P { hp: 30 }].to_column();
    c.update(|p: P| { if p.hp > 15 { p.hp = p.hp - 10; } });
    let ps = c.to_array();
    ps[0].hp + ps[1].hp + ps[2].hp
}
"#,
    );
    assert_eq!(out, "40", "应变成 [10, 10, 20]");
    assert!(fused >= 1, "单 if 该走列内核按行判分支，fused_runs = {fused}");
}

/// if 条件里用捕获做阈值、分支里做捕获减血：两种捕获都从预解析表取。
#[test]
fn update_branch_sees_captures_through_fusion() {
    let (out, fused) = run(
        r#"
struct P { hp: int }

fn main() -> int {
    let t = 15;
    let d = 5;
    let c: column<P> = [P { hp: 10 }, P { hp: 20 }, P { hp: 30 }].to_column();
    c.update(|p: P| { if p.hp > t { p.hp = p.hp - d; } });
    let ps = c.to_array();
    ps[0].hp + ps[1].hp + ps[2].hp
}
"#,
    );
    assert_eq!(out, "50", "应变成 [10, 15, 25]");
    assert!(fused >= 1, "带捕获条件的 if 该走列内核，fused_runs = {fused}");
}

/// if-else：命中与不命中各走一条动作，两条都要落列。
#[test]
fn update_if_else_handles_both_sides() {
    let (out, fused) = run(
        r#"
struct P { hp: int }

fn main() -> int {
    let c: column<P> = [P { hp: 10 }, P { hp: 20 }, P { hp: 30 }].to_column();
    c.update(|p: P| {
        if p.hp > 15 {
            p.hp = p.hp - 10;
        } else {
            p.hp = p.hp + 1;
        }
    });
    let ps = c.to_array();
    ps[0].hp * 100 + ps[1].hp * 10 + ps[2].hp
}
"#,
    );
    assert_eq!(out, "1220", "应变成 [11, 10, 20]");
    assert!(fused >= 1, "if-else 该走列内核，fused_runs = {fused}");
}

/// else-if 链（夹紧血量）：`> 100 → 100`、`< 0 → 0`、其余不动。
#[test]
fn update_else_if_chain_clamps() {
    let (out, fused) = run(
        r#"
struct P { hp: int }

fn main() -> int {
    let c: column<P> = [P { hp: 150 }, P { hp: -5 }, P { hp: 40 }].to_column();
    c.update(|p: P| {
        if p.hp > 100 {
            p.hp = 100;
        } else if p.hp < 0 {
            p.hp = 0;
        }
    });
    let ps = c.to_array();
    ps[0].hp + ps[1].hp + ps[2].hp
}
"#,
    );
    assert_eq!(out, "140", "应变成 [100, 0, 40]");
    assert!(fused >= 1, "else-if 链该走列内核，fused_runs = {fused}");
}

/// else-if 链带 else 兜底。
#[test]
fn update_else_if_chain_with_final_else() {
    let (out, fused) = run(
        r#"
struct P { hp: int }

fn main() -> int {
    let c: column<P> = [P { hp: 150 }, P { hp: -5 }, P { hp: 40 }].to_column();
    c.update(|p: P| {
        if p.hp > 100 {
            p.hp = 100;
        } else if p.hp > 0 {
            p.hp = p.hp + 1;
        } else {
            p.hp = 0;
        }
    });
    let ps = c.to_array();
    ps[0].hp + ps[1].hp + ps[2].hp
}
"#,
    );
    assert_eq!(out, "141", "应变成 [100, 0, 41]");
    assert!(fused >= 1, "带兜底 else 的 else-if 链该走列内核，fused_runs = {fused}");
}

/// match 的字面量臂 + `_` 兜底：lowering 成 Eq 比较链，同一套 Branch 结构。
#[test]
fn update_match_on_literal_arms() {
    let (out, fused) = run(
        r#"
struct Unit { kind: int, hp: int }

fn main() -> int {
    let c: column<Unit> = [
        Unit { kind: 1, hp: 20 },
        Unit { kind: 2, hp: 20 },
        Unit { kind: 9, hp: 20 },
    ].to_column();
    c.update(|p: Unit| {
        match p.kind {
            1 => { p.hp = p.hp - 5 },
            2 => { p.hp = 50 },
            _ => { p.hp = 0 },
        }
    });
    let ps = c.to_array();
    ps[0].hp * 100 + ps[1].hp * 10 + ps[2].hp
}
"#,
    );
    assert_eq!(out, "2000", "应变成 [15, 50, 0]");
    assert!(fused >= 1, "match 字面量臂该走列内核，fused_runs = {fused}");
}

/// 条件两边都是字段：`if p.hp > p.mp`。
#[test]
fn update_compares_two_fields() {
    let (out, fused) = run(
        r#"
struct P { hp: int, mp: int }

fn main() -> int {
    let c: column<P> = [
        P { hp: 5, mp: 10 },
        P { hp: 20, mp: 10 },
        P { hp: 10, mp: 10 },
    ].to_column();
    c.update(|p: P| { if p.hp > p.mp { p.hp = p.hp - 10; } });
    let ps = c.to_array();
    ps[0].hp * 100 + ps[1].hp * 10 + ps[2].hp
}
"#,
    );
    assert_eq!(out, "610", "应变成 [5, 10, 10]（等于不算命中）");
    assert!(fused >= 1, "字段-字段比较该走列内核，fused_runs = {fused}");
}

/// 连续两个 if（discard 位置，值不落槽）：先夹 hp、再补 mp。
#[test]
fn update_handles_consecutive_ifs() {
    let (out, fused) = run(
        r#"
struct P { hp: int, mp: int }

fn main() -> int {
    let c: column<P> = [
        P { hp: 5, mp: 0 },
        P { hp: 50, mp: 30 },
    ].to_column();
    c.update(|p: P| {
        if p.hp < 10 { p.hp = 10; }
        if p.mp < 10 { p.mp = 10; }
    });
    let ps = c.to_array();
    ps[0].hp + ps[0].mp * 10 + ps[1].hp * 100 + ps[1].mp * 1000
}
"#,
    );
    assert_eq!(out, "35110", "第一行 [10,10]，第二行 [50,30] 不变");
    assert!(fused >= 1, "连续两个 if 该走列内核，fused_runs = {fused}");
}

/// 一个分支里多条动作、写不同字段：按顺序都落在这一行上。
#[test]
fn update_branch_with_multiple_actions() {
    let (out, fused) = run(
        r#"
struct P { hp: int, mp: int, alive: bool }

fn main() -> int {
    let c: column<P> = [
        P { hp: 5, mp: 20, alive: true },
        P { hp: 0, mp: 20, alive: false },
        P { hp: 10, mp: 20, alive: true },
    ].to_column();
    c.update(|p: P| {
        if p.hp <= 5 {
            p.hp = 0;
            p.alive = false;
        }
    });
    let ps = c.to_array();
    let n = 0;
    if !ps[0].alive { n = n + 1; }
    if !ps[1].alive { n = n + 10; }
    if ps[2].alive { n = n + 100; }
    n
}
"#,
    );
    assert_eq!(out, "111", "第 0、1 行都应清 hp 并置 alive=false，第 2 行不动");
    assert!(fused >= 1, "分支内多条动作该走列内核，fused_runs = {fused}");
}

/// bool 字段直接作条件，以及 `!` 取反。
#[test]
fn update_bool_field_condition_and_not() {
    let (out, fused) = run(
        r#"
struct P { alive: bool, hp: int }

fn main() -> int {
    let c: column<P> = [
        P { alive: true, hp: 7 },
        P { alive: false, hp: 7 },
    ].to_column();
    c.update(|p: P| { if !p.alive { p.hp = 0; } });
    let ps = c.to_array();
    ps[0].hp * 10 + ps[1].hp
}
"#,
    );
    assert_eq!(out, "70", "alive=false 的那行该被清零");
    assert!(fused >= 1, "bool 字段 + `!` 该走列内核，fused_runs = {fused}");
}

// ---------------------------------------------------------------- 短路条件（&& / ||）

/// `&&`：两侧都成立才改。
#[test]
fn update_and_condition_fuses() {
    let (out, fused) = run(
        r#"
struct P { hp: int, mp: int }

fn main() -> int {
    let c: column<P> = [
        P { hp: 10, mp: 0 },
        P { hp: 0, mp: 10 },
        P { hp: 20, mp: 5 },
        P { hp: 0, mp: 0 },
    ].to_column();
    c.update(|p: P| { if p.hp > 0 && p.mp > 0 { p.hp = p.hp - 100; } });
    let ps = c.to_array();
    let ok = 0;
    if ps[0].hp == 10 { ok = ok + 1; }
    if ps[1].hp == 0 { ok = ok + 2; }
    if ps[2].hp == -80 { ok = ok + 4; }
    if ps[3].hp == 0 { ok = ok + 8; }
    ok
}
"#,
    );
    assert_eq!(out, "15", "只有第三行同时满足两个条件，应变成 [10, 0, -80, 0]");
    assert!(fused >= 1, "`&&` 该走列内核，fused_runs = {fused}");
}

/// `||`：一侧成立就改。
#[test]
fn update_or_condition_fuses() {
    let (out, fused) = run(
        r#"
struct P { hp: int, mp: int }

fn main() -> int {
    let c: column<P> = [
        P { hp: 10, mp: 0 },
        P { hp: 0, mp: 10 },
        P { hp: 0, mp: 0 },
    ].to_column();
    c.update(|p: P| { if p.hp > 0 || p.mp > 0 { p.hp = 7; } });
    let ps = c.to_array();
    ps[0].hp + ps[1].hp + ps[2].hp
}
"#,
    );
    assert_eq!(out, "14", "前两行该被置 7，第三行保持 0");
    assert!(fused >= 1, "`||` 该走列内核，fused_runs = {fused}");
}

/// 优先级：`&&` 比 `||` 紧（`a && b || c` = `(a && b) || c`）。
#[test]
fn update_mixed_and_or_precedence_fuses() {
    let (out, fused) = run(
        r#"
struct P { hp: int, mp: int, alive: bool }

fn main() -> int {
    let c: column<P> = [
        P { hp: 10, mp: 5, alive: false },
        P { hp: 10, mp: 0, alive: false },
        P { hp: 0, mp: 0, alive: true },
        P { hp: 0, mp: 0, alive: false },
    ].to_column();
    c.update(|p: P| {
        if p.hp > 0 && p.mp > 0 || p.alive { p.hp = 1; }
    });
    let ps = c.to_array();
    let ok = 0;
    if ps[0].hp == 1 { ok = ok + 1; }
    if ps[1].hp == 10 { ok = ok + 2; }
    if ps[2].hp == 1 { ok = ok + 4; }
    if ps[3].hp == 0 { ok = ok + 8; }
    ok
}
"#,
    );
    assert_eq!(out, "15", "第 0、2 行该命中，第 1、3 行不动");
    assert!(fused >= 1, "`&&`/`||` 混用该走列内核，fused_runs = {fused}");
}

/// `!(a || b)`：取反作用在短路条件整体上。
#[test]
fn update_not_over_or_condition_fuses() {
    let (out, fused) = run(
        r#"
struct P { hp: int, mp: int }

fn main() -> int {
    let c: column<P> = [
        P { hp: 10, mp: 0 },
        P { hp: 0, mp: 10 },
        P { hp: 0, mp: 0 },
    ].to_column();
    c.update(|p: P| { if !(p.hp > 0 || p.mp > 0) { p.hp = 99; } });
    let ps = c.to_array();
    ps[0].hp + ps[1].hp + ps[2].hp
}
"#,
    );
    assert_eq!(out, "109", "只有第三行两侧都不成立，应变成 [10, 0, 99]");
    assert!(fused >= 1, "`!(a || b)` 该走列内核，fused_runs = {fused}");
}

/// bool 字段直接参与 `&&`，以及右侧带 `!`。
#[test]
fn update_and_with_bool_field_and_not() {
    let (out, fused) = run(
        r#"
struct P { alive: bool, hp: int }

fn main() -> int {
    let c: column<P> = [
        P { alive: true, hp: 5 },
        P { alive: false, hp: 5 },
        P { alive: true, hp: 0 },
    ].to_column();
    c.update(|p: P| { if p.alive && p.hp > 0 { p.hp = 9; } });
    let ps = c.to_array();
    ps[0].hp + ps[1].hp + ps[2].hp
}
"#,
    );
    assert_eq!(out, "14", "只有第一行 alive 且 hp>0，应变成 [9, 5, 0]");
    assert!(fused >= 1, "bool 字段参与 `&&` 该走列内核，fused_runs = {fused}");
}

/// 短路语义：`&&` 左边为假、`||` 左边为真时，右边不求值（除零不报错）。
#[test]
fn update_short_circuit_skips_rhs_errors() {
    let (out, fused) = run(
        r#"
struct P { hp: int }

fn main() -> int {
    let d = 0;
    let c: column<P> = [P { hp: 5 }, P { hp: 7 }].to_column();
    c.update(|p: P| { if d != 0 && p.hp / d > 0 { p.hp = 0; } });
    c.update(|p: P| { if d == 0 || p.hp / d > 0 { p.hp = p.hp + 1; } });
    let ps = c.to_array();
    ps[0].hp + ps[1].hp
}
"#,
    );
    assert_eq!(out, "14", "第一条不该触发除零（保持 [5,7]），第二条直接命中（+1 → [6,8]）");
    assert!(fused >= 2, "两条短路条件都该走列内核，fused_runs = {fused}");
}

// ---------------------------------------------------------------- 条件里的算术

/// 条件左侧是简单算术：`p.hp - d > 0`。
#[test]
fn update_condition_with_arithmetic_on_left() {
    let (out, fused) = run(
        r#"
struct P { hp: int }

fn main() -> int {
    let d = 3;
    let c: column<P> = [P { hp: 10 }, P { hp: 3 }, P { hp: 1 }].to_column();
    c.update(|p: P| { if p.hp - d > 0 { p.hp = p.hp - d; } });
    let ps = c.to_array();
    ps[0].hp + ps[1].hp + ps[2].hp
}
"#,
    );
    assert_eq!(out, "11", "只有第一行 hp-d>0，应变成 [7, 3, 1]");
    assert!(fused >= 1, "条件里的简单算术该走列内核，fused_runs = {fused}");
}

/// 条件两侧都有算术：`p.hp - d > p.mp + 1`（右侧还带常量）。
#[test]
fn update_condition_arithmetic_on_both_sides() {
    let (out, fused) = run(
        r#"
struct P { hp: int, mp: int }

fn main() -> int {
    let d = 3;
    let c: column<P> = [
        P { hp: 10, mp: 5 },
        P { hp: 10, mp: 6 },
    ].to_column();
    c.update(|p: P| { if p.hp - d > p.mp + 1 { p.hp = 0; } });
    let ps = c.to_array();
    ps[0].hp + ps[1].hp
}
"#,
    );
    assert_eq!(out, "10", "第一行 7>6 命中清 0；第二行 7>7 不成立保持 10");
    assert!(fused >= 1, "两侧算术比较该走列内核，fused_runs = {fused}");
}

/// 算术可以嵌套（含标量之间的子式），标量也可以在比较左侧。
#[test]
fn update_condition_nested_arithmetic_and_scalar_left() {
    let (out, fused) = run(
        r#"
struct P { hp: int }

fn main() -> int {
    let d = 3;
    let c: column<P> = [P { hp: 10 }, P { hp: 6 }, P { hp: 5 }].to_column();
    // d * 2 = 6：10-6=4>0 命中；6-6=0、5-6=-1 不命中
    c.update(|p: P| { if p.hp - d * 2 > 0 { p.hp = 0; } });
    // 0 < hp - d：hp=5 → 2>0 命中 → 5+1 = 6；hp=6 → 3>0 命中 → 7
    c.update(|p: P| { if 0 < p.hp - d { p.hp = p.hp + 1; } });
    let ps = c.to_array();
    ps[0].hp + ps[1].hp + ps[2].hp
}
"#,
    );
    assert_eq!(out, "13", "应变成 [0, 7, 6]");
    assert!(fused >= 2, "嵌套算术与标量在左都该走列内核，fused_runs = {fused}");
}

/// 非整数条件（字符串比较）走的是"原子快路径 → 慢路径"回退，但整个
/// `update` 仍是列内核，结果与逐行解释一致。
#[test]
fn update_condition_with_string_comparison_falls_back_per_row() {
    let (out, fused) = run(
        r#"
struct P { name: string, hp: int }

fn main() -> int {
    let c: column<P> = [
        P { name: "hero", hp: 10 },
        P { name: "npc", hp: 20 },
    ].to_column();
    c.update(|p: P| { if p.name == "hero" { p.hp = 0; } });
    let ps = c.to_array();
    ps[0].hp + ps[1].hp
}
"#,
    );
    assert_eq!(out, "20", "hero 清 0，npc 保持 20");
    assert!(fused >= 1, "字符串条件仍应是可融合的 update，fused_runs = {fused}");
}

/// 两层以上、无法折成一层算术的条件（`(hp - mp) * 2`）逐行回退慢路径，
/// 但结果必须对。
#[test]
fn update_condition_deep_nested_arithmetic_falls_back_per_row() {
    let (out, fused) = run(
        r#"
struct P { hp: int, mp: int }

fn main() -> int {
    let c: column<P> = [
        P { hp: 10, mp: 3 },
        P { hp: 5, mp: 8 },
    ].to_column();
    c.update(|p: P| { if (p.hp - p.mp) * 2 > 0 { p.hp = 0; } });
    let ps = c.to_array();
    ps[0].hp * 10 + ps[1].hp
}
"#,
    );
    assert_eq!(out, "5", "第一行 (10-3)*2>0 命中清 0；第二行不成立保持 5");
    assert!(fused >= 1, "深层算术条件仍应是可融合的 update，fused_runs = {fused}");
}

/// 条件里的整数溢出照样报错（快路径 checked 失败 → 慢路径同一份 `Vm::arith`）。
#[test]
fn update_condition_overflow_is_an_error() {
    let msg = run_err(
        r#"
struct P { hp: int }

fn main() -> int {
    let max = 9223372036854775807;
    let c: column<P> = [P { hp: 1 }].to_column();
    c.update(|p: P| { if p.hp + max > 0 { p.hp = 0; } });
    0
}
"#,
    );
    assert!(
        msg.contains("outside the 64-bit integer range"),
        "条件里的溢出该报错：{msg}"
    );
}

/// 常量折叠时溢出的条件（`max + 1`）不能被折成一个静默的值，要回退慢路径报错。
#[test]
fn update_condition_constant_fold_overflow_is_an_error() {
    let msg = run_err(
        r#"
struct P { hp: int }

fn main() -> int {
    let max = 9223372036854775807;
    let c: column<P> = [P { hp: 1 }].to_column();
    c.update(|p: P| { if p.hp > max + 1 { p.hp = 0; } });
    0
}
"#,
    );
    assert!(
        msg.contains("outside the 64-bit integer range"),
        "折叠溢出该回退慢路径报错：{msg}"
    );
}

// ---------------------------------------------------------------- 回退路径

/// 嵌套 if（分支里再嵌分支）认不出 → 回退逐行解释，**但必须写回列**。
#[test]
fn update_falls_back_on_nested_branches_but_still_writes_back() {
    let (out, fused) = run(
        r#"
struct P { hp: int }

fn main() -> int {
    let c: column<P> = [P { hp: 10 }, P { hp: 25 }, P { hp: 40 }].to_column();
    c.update(|p: P| {
        if p.hp > 15 {
            if p.hp > 30 {
                p.hp = 1;
            }
        }
    });
    let ps = c.to_array();
    ps[0].hp * 100 + ps[1].hp * 10 + ps[2].hp
}
"#,
    );
    assert_eq!(out, "1251", "应变成 [10, 25, 1]");
    assert_eq!(fused, 0, "嵌套 if 暂不支持，应回退逐行解释");
}

/// 条件里调用函数认不出 → 回退且写回。
#[test]
fn update_falls_back_on_condition_with_call() {
    let (out, fused) = run(
        r#"
struct P { hp: int }

fn zero() -> int { 0 }

fn main() -> int {
    let c: column<P> = [P { hp: 10 }, P { hp: 0 }].to_column();
    c.update(|p: P| {
        if p.hp > zero() {
            p.hp = 0;
        }
    });
    let ps = c.to_array();
    ps[0].hp + ps[1].hp
}
"#,
    );
    assert_eq!(out, "0", "应变成 [0, 0]");
    assert_eq!(fused, 0, "条件里有函数调用不该算命中内核");
}

/// 跨字段赋值（`p.hp = p.mp`）也不在白名单 → 回退且写回。
#[test]
fn update_falls_back_on_cross_field_assignment() {
    let (out, fused) = run(
        r#"
struct P { hp: int, mp: int }

fn main() -> int {
    let c: column<P> = [P { hp: 1, mp: 8 }, P { hp: 2, mp: 9 }].to_column();
    c.update(|p: P| { p.hp = p.mp });
    let ps = c.to_array();
    ps[0].hp * 10 + ps[1].hp
}
"#,
    );
    assert_eq!(out, "89", "hp 应变成 [8, 9]");
    assert_eq!(fused, 0, "跨字段赋值不该算命中内核");
}

/// 空列上 `update` 是空操作，不崩、不造行。
#[test]
fn update_on_an_empty_column_is_a_noop() {
    let (out, _fused) = run(
        r#"
struct P { hp: int }

fn main() -> int {
    let c: column<P> = [];
    c.update(|p: P| { p.hp = 100 });
    c.update(|p: P| { p.hp = p.hp - 1 });
    c.len()
}
"#,
    );
    assert_eq!(out, "0");
}

// ---------------------------------------------------------------- 算术语义

/// 溢出报错，不静默回绕 —— 和逐行解释走同一份 `Vm::arith`。
#[test]
fn update_overflow_is_an_error() {
    let msg = run_err(
        r#"
struct P { hp: int }

fn main() -> int {
    let d = 9223372036854775807;
    let c: column<P> = [P { hp: 1 }].to_column();
    c.update(|p: P| { p.hp = p.hp + d });
    0
}
"#,
    );
    assert!(
        msg.contains("outside the 64-bit integer range"),
        "溢出该报错而不是回绕：{msg}"
    );
}

/// 除以零报错 —— 走内核也不把语义吃掉。
#[test]
fn update_division_by_zero_is_an_error() {
    let msg = run_err(
        r#"
struct P { hp: int }

fn main() -> int {
    let d = 0;
    let c: column<P> = [P { hp: 10 }].to_column();
    c.update(|p: P| { p.hp = p.hp / d });
    0
}
"#,
    );
    assert!(
        msg.contains("division by zero"),
        "除以零该报错：{msg}"
    );
}

/// 字符串拼接也走 `arith`：不算白名单（非整数快路），但结果要对。
#[test]
fn update_adds_strings_through_arith() {
    let (out, fused) = run(
        r#"
struct P { name: string }

fn main() -> int {
    let suffix = "!";
    let c: column<P> = [P { name: "a" }, P { name: "b" }].to_column();
    c.update(|p: P| { p.name = p.name + suffix });
    let ps = c.to_array();
    let n = 0;
    if ps[0].name == "a!" { n = n + 1; }
    if ps[1].name == "b!" { n = n + 1; }
    n
}
"#,
    );
    assert_eq!(out, "2", "字符串拼接更新应写回列");
    assert!(fused >= 1, "`字段 + 捕获` 仍是可融合的更新形状，fused_runs = {fused}");
}

// ---------------------------------------------------------------- 静态面

/// `column.update` 要一个函数实参 —— 非函数在分析期就拦。
#[test]
fn update_rejects_a_non_function_argument() {
    let ds = diags_of(
        r#"
struct P { hp: int }

fn main() -> int {
    let c: column<P> = [P { hp: 1 }].to_column();
    c.update(42);
    0
}
"#,
    );
    assert!(
        ds.iter().any(|d| d.contains("`update` takes a function")),
        "该报要函数：{ds:?}"
    );
}

/// 参数个数不对也在分析期拦。
#[test]
fn update_rejects_the_wrong_arity() {
    let ds = diags_of(
        r#"
struct P { hp: int }

fn main() -> int {
    let c: column<P> = [P { hp: 1 }].to_column();
    c.update(|p: P| { p.hp = 1 }, 2);
    0
}
"#,
    );
    assert!(
        ds.iter().any(|d| d.contains("`column.update` takes 1")),
        "该报参数个数：{ds:?}"
    );
}