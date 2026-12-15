//! 融合内核与 GC 的隐性契约（ADR-088 §风险）。
//!
//! `run_fused` 的 `out` / `buf` 是 Rust 堆上的 `Vec<Value>`，**不在 GC 根里**
//! （根只有寄存器栈、字面量去重表、挂起的协程）。现在之所以安全，是因为
//! `collect` 只发生在解释器主循环的**两条指令之间**，而融合内核是在一条指令
//! （`CallBuiltin`）的处理中间跑完的，中途回不到那个安全点。
//!
//! 这条契约原先没有任何测试钉着：把 GC 改成"分配点立即收集"，或者给融合内核加
//! 一条 `GcCheck`，都会让 `out` 里已经算好、还没交给栈槽的值被静默收掉。下面这
//! 条用**批内分配量跨过 GC 阈值**把这个场景摆出来：融合期间分配 5000 个字符串
//! （`DEFAULT_GC_THRESHOLD = 4096`），如果内核会在中途扫描，结果必然读出错值。

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use rua::bridge::RuaHandle;
use rua::core::MemoryLoader;
use rua::{Compiler, ExternalSymbols, Value, Vm};

struct Node {
    n: i64,
}

#[rua::handle]
impl Node {
    fn new(n: i64) -> Node {
        Node { n }
    }

    /// 每次调用都**新分配一个字符串** —— 这是让 `alloc_since_gc` 真的涨上去的
    /// 那一半。返回标量（`get`）测不出问题：`Value::Int` 不在 arena 里。
    fn tag(&self) -> String {
        format!("node-{}", self.n)
    }
}

fn run(src: &str) -> (Vm, Arc<rua::Unit>, Rc<RefCell<Vec<i64>>>) {
    let created = Rc::new(RefCell::new(Vec::new()));

    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = ExternalSymbols::default();
    rua::std::declare(&mut ext);
    __rua_methods_Node_declare(&mut ext);
    ext.declare_host_fn_full("new_node", &["int"], Some("Node"));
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
    cc = cc.with_host("new_node", 1);
    cc = cc.with_hosts(__RUA_HOSTS_NODE);
    let unit = cc
        .with_type_methods(__RUA_METHODS_NODE)
        .with_externals(&ext)
        .compile_graph(&graph)
        .unwrap_or_else(|e| panic!("编译失败：{}", e.message));

    let mut vm = Vm::new();
    rua::std::install(&mut vm);
    __rua_methods_Node(&mut vm);
    let give = Rc::clone(&created);
    vm.register("new_node", move |vm: &mut Vm, args: &[Value]| {
        let n = match args.first() {
            Some(Value::Int(i)) => *i,
            _ => 0,
        };
        give.borrow_mut().push(n);
        Ok(<Node as RuaHandle>::share_rc(
            Rc::new(RefCell::new(Node::new(n))),
            vm,
        ))
    });
    vm.attach_unit(Arc::clone(&unit));

    (vm, unit, created)
}

/// 融合内核在一批里分配超过 GC 阈值时，已经算好的结果不能被收掉。
#[test]
fn fused_batch_survives_crossing_the_gc_threshold() {
    // 5000 > DEFAULT_GC_THRESHOLD(4096)：`map` 期间必然有 `tick()` 把
    // `gc_pending` 置起来。如果内核中途会扫描，`out` 里的字符串就会变成悬垂引用。
    let src = r#"
fn main() -> string {
    let ns: array<Node> = [];
    let i = 0;
    while i < 5000 {
        ns.push(new_node(i));
        i += 1;
    }
    let tags = ns.map(|n: Node| -> string { n.tag() });
    return tags[4999];
}
"#;

    let (mut vm, unit, _created) = run(src);
    let before = vm.gc_runs();
    let v = vm.call(&unit, "main::main").expect("运行不该失败");
    assert!(
        vm.fused_runs > 0,
        "这条路径必须真的走融合内核，否则测的不是要测的东西"
    );
    assert_eq!(
        vm.display_value(&v),
        "node-4999",
        "批内跨过 GC 阈值后，最后一个元素的值仍必须是它自己的 —— \
         收到错值/None 就说明 `out` 在融合期间被扫了"
    );
    // 头一个元素也要验：误收通常先咬住"最早进 out、离开根最远"的那几个。
    let src2 = r#"
fn main() -> string {
    let ns: array<Node> = [];
    let i = 0;
    while i < 5000 {
        ns.push(new_node(i));
        i += 1;
    }
    let tags = ns.map(|n: Node| -> string { n.tag() });
    return tags[0];
}
"#;
    let (mut vm2, unit2, _) = run(src2);
    let v2 = vm2.call(&unit2, "main::main").expect("运行不该失败");
    assert_eq!(vm2.display_value(&v2), "node-0");
    // 顺带记一笔"确实扫过"：整段脚本的分配远不止 4096，回收至少跑过一轮；
    // 但那一轮必须落在指令边界上，不能落在 `run_fused` 的循环里。
    assert!(
        vm2.gc_runs() > before,
        "5000 次元素分配 + 5000 次字符串分配之后应当至少扫过一轮 GC"
    );
}

/// 融合产出的数组交给栈槽之后，显式回收一轮仍然可读 —— 钉住"结果确实被根接住"。
#[test]
fn fused_result_is_reachable_after_an_explicit_collect() {
    let src = r#"
fn main() -> string {
    let ns: array<Node> = [];
    let i = 0;
    while i < 200 {
        ns.push(new_node(i));
        i += 1;
    }
    let tags = ns.map(|n: Node| -> string { n.tag() });
    return tags[199];
}
"#;
    let (mut vm, unit, _) = run(src);
    let v = vm.call(&unit, "main::main").expect("运行不该失败");
    assert!(vm.fused_runs > 0, "必须走融合内核");
    // 值已经退回宿主这一侧，再扫一轮不该影响它是什么。
    let shown = vm.display_value(&v);
    vm.collect();
    assert_eq!(shown, "node-199");
    assert_eq!(vm.display_value(&v), "node-199");
}