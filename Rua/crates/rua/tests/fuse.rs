//! 闭包体融合（ADR-088）。
//!
//! 这套机制的核心承诺是**"融了要更快、不融也要一样"**，所以这里测两件事：
//! 1. 该融的真的走了批量内核（`vm.fused_runs > 0`，这是唯一可观测信号）；
//! 2. 融合与非融合算出来的**结果逐个相同**（回退路径不会改变语义）。
//!
//! 另外测一条容易写错的：一个闭包里多次调用**每一条都要执行**，不是只取最后一条。

#![allow(dead_code)]

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use rua::bridge::RuaHandle;
use rua::core::MemoryLoader;
use rua::{Compiler, ExternalSymbols, Value, Vm};

struct Counter {
    n: i64,
}

#[rua::handle]
impl Counter {
    fn new(n: i64) -> Counter {
        Counter { n }
    }

    fn get(&self) -> i64 {
        self.n
    }

    fn add(&mut self, d: i64) -> i64 {
        self.n += d;
        self.n
    }
}

/// 跑一段脚本，返回 `(main 的返回值, 融合次数, 宿主那个对象)`。
fn run(src: &str) -> (String, usize, Rc<RefCell<Counter>>) {
    let shared = Rc::new(RefCell::new(Counter { n: 0 }));

    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = ExternalSymbols::default();
    rua::std::declare(&mut ext);
    __rua_methods_Counter_declare(&mut ext);
    ext.declare_host_fn_full("new_counter", &[], Some("Counter"));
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
    cc = cc.with_host("new_counter", 0);
    cc = cc.with_hosts(__RUA_HOSTS_COUNTER);
    let unit = cc
        .with_type_methods(__RUA_METHODS_COUNTER)
        .with_externals(&ext)
        .compile_graph(&graph)
        .unwrap_or_else(|e| panic!("编译失败：{}", e.message));

    let mut vm = Vm::new();
    rua::std::install(&mut vm);
    __rua_methods_Counter(&mut vm);
    let give = Rc::clone(&shared);
    vm.register("new_counter", move |vm: &mut Vm, _args: &[Value]| {
        Ok(<Counter as RuaHandle>::share_rc(Rc::clone(&give), vm))
    });
    vm.attach_unit(Arc::clone(&unit));

    let v = vm.call(&unit, "main::main").expect("运行不该失败");
    let shown = vm.display_value(&v);
    (shown, vm.fused_runs, shared)
}

/// 造 `n` 个句柄的样板。
fn script(body: &str) -> String {
    format!(
        r#"
fn main() -> int {{
    let hs: array<Counter> = [];
    let j = 0;
    while j < 100 {{
        hs.push(new_counter());
        j = j + 1;
    }}
{body}
}}
"#
    )
}

/// 纯方法调用的闭包走批量内核。
#[test]
fn pure_method_closure_takes_the_fused_path() {
    let (out, fused, _) = run(&script("    let r = hs.map(|h: Counter| -> int { h.get() });\n    r[0] + r.len()"));
    assert_eq!(out, "100", "每元素返回 0，长度 100");
    assert!(fused > 0, "这条应当走融合，fused_runs = {fused}");
}

/// 融合与回退算出来的结果必须逐个相同。
///
/// 左边是纯方法调用（融合），右边多了一个 `+ 0`（不在白名单，回退）。
/// 两条路径的分歧只可能出在"漏执行"或"结果取错槽"，这里逐个比就藏不住。
#[test]
fn fused_and_fallback_agree() {
    let (out, fused, _) = run(&script(
        r#"
    let a = hs.map(|h: Counter| -> int { h.get() });
    let b = hs.map(|h: Counter| -> int { h.get() + 0 });
    let i = 0;
    let bad = 0;
    while i < a.len() {
        if a[i] != b[i] { bad = bad + 1; }
        i = i + 1;
    }
    bad
"#,
    ));
    assert_eq!(out, "0", "融合与回退的结果必须一致");
    assert!(fused > 0, "至少前半段应当融合");
}

/// 一个闭包里多次调用：**每一条都要执行**，返回值取最后一条。
#[test]
fn every_call_in_the_body_runs() {
    let (out, fused, shared) = run(&script(
        "    let r = hs.map(|h: Counter| -> int { h.add(1); h.add(2) });\n    r[0] + r.len()",
    ));
    // 每条跑两遍：100 个元素 × 3 = 300；最后一条的结果是 3。
    assert_eq!(out, "103", "r[0] 应当是 3，长度 100");
    assert!(fused > 0, "两条调用的形态应当融合");
    // 每个元素被加 1+2，最后一个是 300。
    assert_eq!(shared.borrow().n, 300, "副作用必须落到宿主对象上");
}

/// 闭包体里没有方法调用（只有算术）时整体回退，不计数。
#[test]
fn a_closure_without_method_calls_does_not_fuse() {
    let (out, fused, _) = run(
        r#"
fn main() -> int {
    let xs: array<int> = [1, 2, 3];
    let r = xs.map(|x: int| -> int { x + 1 });
    r[0] + r[1] + r[2]
}
"#,
    );
    assert_eq!(out, "9");
    assert_eq!(fused, 0, "没有方法调的闭包没有可批量化的东西");
}

/// `int` 上的宿主方法（`abs`）也能融合 —— 元素不是句柄也可以。
#[test]
fn int_method_calls_fuse_too() {
    let (out, fused, _) = run(
        r#"
fn main() -> int {
    let xs: array<int> = [-1, -2, -3];
    let r = xs.map(|x: int| -> int { x.abs() });
    r[0] + r[1] + r[2]
}
"#,
    );
    assert_eq!(out, "6");
    assert!(fused > 0, "int 的 abs 也是宿主方法，应当融合");
}

/// 实参是**捕获**（不是字面常量）也要融合 —— `|h| h.add(d)` 是最常见的写法。
///
/// 捕获在整批里恒定，所以批量内核读一次、每元素复用；语义与逐元素读同一格。
#[test]
fn a_captured_argument_still_fuses() {
    let (out, fused, shared) = run(&script(
        "    let d = 3;\n    let r = hs.map(|h: Counter| -> int { h.add(d) });\n    r[0] + r.len()",
    ));
    // 每个元素 +3，最后一个是 300；r[0] 是 3。
    assert_eq!(out, "103");
    assert_eq!(shared.borrow().n, 300, "捕获实参必须传对，副作用才落得对");
    assert!(fused > 0, "捕获实参不该把它踢出批量路径");
}

/// 两个调用混着来：第一个实参是常量、第二个是捕获。
#[test]
fn mixed_constant_and_captured_arguments() {
    let (out, fused, _) = run(&script(
        "    let d = 4;\n    let r = hs.map(|h: Counter| -> int { h.add(1); h.add(d) });\n    r[0] + r.len()",
    ));
    // 每个元素 +1 再 +4，最后一个是 500；r[0] 是 5。
    assert_eq!(out, "105");
    assert!(fused > 0, "常量 + 捕获的混合实参应当融合");
}

/// 字符串的宿主方法带捕获实参：`s.count(sep)`。
#[test]
fn captured_argument_on_string_methods_too() {
    let (out, fused, _) = run(
        r#"
fn main() -> int {
    let ss: array<string> = ["a,b", "c,d,e"];
    let sep = ",";
    let r = ss.map(|s: string| -> int { s.count(sep) });
    r[0] + r[1]
}
"#,
    );
    assert_eq!(out, "3");
    assert!(fused > 0, "带捕获实参的字符串方法也应当融合");
}

/// 字符串的方法（`len` / `split` …）也是宿主方法，走的是同一张表 —— 所以也融合。
#[test]
fn string_elements_fuse_too() {
    let (out, fused, _) = run(
        r#"
fn main() -> int {
    let ss: array<string> = ["a", "bb", "ccc"];
    let r = ss.map(|s: string| -> int { s.len() });
    r[0] + r[1] + r[2]
}
"#,
    );
    assert_eq!(out, "6");
    assert!(fused > 0, "字符串方法走同一张宿主方法表，应当融合");
}

// ---------------------------------------------------------------- 值投影

#[rua::module(name = "demo")]
mod demo {
    #[rua::ty]
    pub struct Enc {
        pub n: i64,
    }

    /// 宿主侧已有的实现，导出成 `demo::Enc` 的方法（`#[rua::impls]`）。
    #[rua::impls]
    impl Enc {
        fn bump(&self) -> i64 {
            self.n + 1
        }
    }
}

/// 值投影对象（`#[rua::ty]`）的宿主方法也在同一张表里，所以也融合。
#[test]
fn value_projection_elements_fuse_too() {
    let src = r#"
mod demo { struct Enc { n: int } }

fn main() -> int {
    let xs = [demo::Enc { n: 1 }, demo::Enc { n: 2 }, demo::Enc { n: 3 }];
    let r = xs.map(|e: demo::Enc| -> int { e.bump() });
    r[0] + r[1] + r[2]
}
"#;
    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = ExternalSymbols::default();
    rua::std::declare(&mut ext);
    __rua_demo_declare(&mut ext);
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
    cc = cc
        .with_hosts(__RUA_HOSTS_DEMO)
        .with_type_methods(__RUA_METHODS_DEMO);
    let unit = cc
        .compile_graph(&graph)
        .unwrap_or_else(|e| panic!("编译失败：{}", e.message));

    let mut vm = Vm::new();
    rua::std::install(&mut vm);
    __rua_demo_install(&mut vm);
    vm.attach_unit(Arc::clone(&unit));

    let v = vm.call(&unit, "main::main").expect("运行不该失败");
    assert_eq!(vm.display_value(&v), "9");
    assert!(vm.fused_runs > 0, "值投影的宿主方法应当融合");
}

/// 脚本自己写的同名方法**优先**（和解释器的分派顺序一致），这时绝对不能融合 ——
/// 融合路径只会看到宿主那份实现，融了就等于把脚本的 `impl` 悄悄跳过。
#[test]
fn a_script_impl_shadows_the_host_method_and_blocks_fusion() {
    let src = r#"
mod demo {
    pub struct Enc { n: int }
    impl Enc {
        fn bump(self) -> int { 1000 }
    }
}

fn main() -> int {
    let xs = [demo::Enc { n: 1 }, demo::Enc { n: 2 }];
    let r = xs.map(|e: demo::Enc| -> int { e.bump() });
    r[0] + r[1]
}
"#;
    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = ExternalSymbols::default();
    rua::std::declare(&mut ext);
    __rua_demo_declare(&mut ext);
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
    cc = cc
        .with_hosts(__RUA_HOSTS_DEMO)
        .with_type_methods(__RUA_METHODS_DEMO);
    let unit = cc
        .compile_graph(&graph)
        .unwrap_or_else(|e| panic!("编译失败：{}", e.message));

    let mut vm = Vm::new();
    rua::std::install(&mut vm);
    __rua_demo_install(&mut vm);
    vm.attach_unit(Arc::clone(&unit));

    let v = vm.call(&unit, "main::main").expect("运行不该失败");
    assert_eq!(vm.display_value(&v), "2000", "必须调到脚本那份，不是宿主那份");
    assert_eq!(vm.fused_runs, 0, "脚本 impl 覆盖了同名方法，不能融合");
}

/// 闭包体里有算术 → 判不出来 → 回退，但结果仍然对。
#[test]
fn arithmetic_body_falls_back_but_stays_correct() {
    let (out, fused, _) = run(&script(
        "    let r = hs.map(|h: Counter| -> int { h.get() + 7 });\n    r[0] + r.len()",
    ));
    assert_eq!(out, "107");
    assert_eq!(fused, 0, "带算术的闭包不融合");
}

// ---------------------------------------------------------------- for_each

/// `for_each` 只要副作用：融合路径照走，结果整批丢掉。
#[test]
fn for_each_fuses_and_drops_the_result() {
    let (_, fused, shared) = run(&script(
        "    hs.for_each(|h: Counter| -> int { h.add(1) });\n    0",
    ));
    // 100 个元素各 +1，宿主对象从 0 变成 100。
    assert_eq!(shared.borrow().n, 100, "副作用必须逐个落到宿主对象上");
    assert!(fused > 0, "`for_each` + 纯方法调用应当融合，fused_runs = {fused}");
}

/// `for_each` 的回退路径同样要跑满每个元素（不能因为"没有结果"就跳过）。
#[test]
fn for_each_falls_back_but_still_runs_every_element() {
    let (_, fused, shared) = run(&script(
        "    hs.for_each(|h: Counter| -> int { h.add(1 + 0) });\n    0",
    ));
    assert_eq!(shared.borrow().n, 100, "回退路径也必须逐个执行");
    assert_eq!(fused, 0, "带算术的闭包不融合");
}

