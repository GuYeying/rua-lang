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

/// 元素不是句柄（这里是 int）时整体回退，不计数。
#[test]
fn non_handle_elements_do_not_fuse() {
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
    assert_eq!(fused, 0, "int 元素不该进批量内核");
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