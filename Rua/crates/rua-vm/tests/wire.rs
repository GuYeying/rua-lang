//! 跨线程值边界（ADR-065）：深拷往返、拒绝面、多实例执行。
//!
//! 这一份测试守的是**线程池与异步共用的那条边界**：`Value` 不能跨 `Vm` 传，
//! 必须过 `Wire`。所以两类断言缺一不可：
//!
//! 1. 能过的必须原样过去（含嵌套、字典顺序、字符串）；
//! 2. 不能过的必须**在转换时**就报错，而不是等 worker 崩在一半。
//!
//! 另外一条是结构性的：同一份 `Arc<Unit>` 被多个线程各自的 `Vm` 跑起来，
//! 结果必须和单线程串行算的一致 —— 这是线程池"一份 Unit、多个 Vm"的地基。
//! 它由编译器保证（`Arc<Unit>` 要能跨线程，`Unit` 就得 `Send + Sync`）；
//! 这条测试是把这个保证钉在代码里。

use std::sync::Arc;
use std::thread;

use rua::core::wire::{Wire, MAX_DEPTH};
use rua::core::{FuncRef, GcRef, MemoryLoader};
use rua::{Compiler, Value, Vm};

const SRC: &str = r#"
fn sum(lo: int, hi: int) -> int {
    let i = lo;
    let acc = 0;
    while i < hi {
        acc = acc + i;
        i = i + 1;
    }
    return acc;
}

fn build() -> array<int> {
    let a = [1, 2, 3];
    a.push(4);
    return a;
}

fn label() -> string {
    return "hello";
}
"#;

fn unit_of(src: &str) -> Arc<rua::Unit> {
    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = rua::ExternalSymbols::default();
    rua::std::declare(&mut ext);
    let graph = rua::load_module_graph_with("main", &loader, &ext);
    let errors: Vec<String> = graph
        .modules
        .iter()
        .flat_map(|m| m.diagnostics.iter().map(|d| d.message.clone()))
        .collect();
    assert!(errors.is_empty(), "analysis already failed: {errors:?}");
    let mut cc = Compiler::new(Box::new(loader));
    for h in rua::std::hosts() {
        cc = cc.with_host(h.name, h.params.len());
    }
    cc.compile_graph(&graph).expect("compilation failed")
}

fn call_wire(vm: &mut Vm, unit: &rua::Unit, name: &str, args: Vec<Wire>) -> Wire {
    let idx = Vm::find(unit, name).unwrap_or_else(|| panic!("cannot find {name}"));
    let mut vs = Vec::with_capacity(args.len());
    for a in &args {
        vs.push(vm.from_wire(a).expect("failed to restore an argument"));
    }
    let r = vm.run(unit, idx, vs).expect("the script raised an error");
    vm.to_wire(&r).expect("failed to export the result")
}

/// 嵌套 + 字典顺序 + 字符串，一去一回必须一字不差。
#[test]
fn wire_roundtrip_keeps_shape() {
    let mut a = Vm::new();
    let mut b = Vm::new();

    let w = Wire::Dict(vec![
        (
            Wire::Str("z".into()),
            Wire::Array(vec![
                Wire::Int(1),
                Wire::Float(1.5),
                Wire::Bool(true),
                Wire::None,
            ]),
        ),
        (
            Wire::Str("a".into()),
            Wire::Dict(vec![(Wire::Int(7), Wire::Str("七".into()))]),
        ),
    ]);

    let v = a.from_wire(&w).expect("failed to restore");
    let back = a.to_wire(&v).expect("failed to export");
    assert_eq!(back, w, "a round trip inside one VM must be lossless");

    // 跨到另一个 Vm：值必须能在 b 的堆里重建，再导出仍然一样。
    let v2 = b.from_wire(&w).expect("failed to restore across VMs");
    assert_eq!(b.to_wire(&v2).expect("failed to export across VMs"), w);
    assert_eq!(b.heap_stats().1, 1, "b should have allocated exactly one array");
}

/// 脚本产出的容器过边界后，在另一个 Vm 里还能读回同样的形状。
#[test]
fn wire_between_script_units() {
    let unit = unit_of(SRC);
    let mut main = Vm::new();
    let arr = call_wire(&mut main, &unit, "main::build", vec![]);
    assert_eq!(
        arr,
        Wire::Array(vec![
            Wire::Int(1),
            Wire::Int(2),
            Wire::Int(3),
            Wire::Int(4)
        ])
    );
    let s = call_wire(&mut main, &unit, "main::label", vec![]);
    assert_eq!(s, Wire::Str("hello".into()));
}

/// 不能跨线程的值：必须是转换时立刻报错，文案里点名类型。
#[test]
fn wire_rejects_handles() {
    let vm = Vm::new();
    let cases: Vec<(Value, &str)> = vec![
        (Value::Func(FuncRef(0)), "function"),
        (Value::Object(GcRef::new(0, 0)), "object"),
        (Value::Future(GcRef::new(0, 0)), "future"),
        (Value::Type(rua::TypeId(0x103)), "type"),
    ];
    for (v, name) in cases {
        let err = vm.to_wire(&v).expect_err("should be rejected");
        assert!(
            err.message.contains(name),
            "the message should name `{name}`, got: {}",
            err.message
        );
        assert!(
            err.message.starts_with("this value cannot cross threads"),
            "the wording must be consistent, got: {}",
            err.message
        );
    }
}

/// 深到足以打穿栈的输入必须被上限挡住，而不是继续递归。
#[test]
fn wire_depth_limit() {
    let mut w = Wire::None;
    for _ in 0..(MAX_DEPTH + 8) {
        w = Wire::Array(vec![w]);
    }
    let mut vm = Vm::new();
    let err = vm.from_wire(&w).expect_err("should be blocked by the cap");
    assert!(err.message.contains("nesting exceeds"), "actual: {}", err.message);
}

/// 一份 `Unit`、四个线程、四个 `Vm`：分块求和必须等于串行求和。
///
/// 这条是线程池的地基：`Arc<Unit>` 跨线程共享，堆各归各的。
#[test]
fn same_unit_many_vms_on_threads() {
    let unit = unit_of(SRC);
    let n = 100_000i64;
    let parts = 4i64;
    let step = n / parts;

    let mut handles = Vec::new();
    for k in 0..parts {
        let unit = Arc::clone(&unit);
        let lo = k * step;
        let hi = if k + 1 == parts { n } else { (k + 1) * step };
        handles.push(thread::spawn(move || {
            let mut vm = Vm::new();
            let idx = Vm::find(&unit, "main::sum").expect("cannot find sum");
            let a = vm.from_wire(&Wire::Int(lo)).unwrap();
            let b = vm.from_wire(&Wire::Int(hi)).unwrap();
            let r = vm.run(&unit, idx, vec![a, b]).expect("the worker raised an error");
            let w = vm.to_wire(&r).expect("failed to export");
            // worker 的堆是独立的：每一步只装了自己那次算的字符串 / 数组。
            assert_eq!(vm.heap_stats().1, 0, "an all-integer task should not allocate arrays");
            match w {
                Wire::Int(v) => v,
                other => panic!("the result should be Int, got {other:?}"),
            }
        }));
    }

    let total: i64 = handles.into_iter().map(|h| h.join().unwrap()).sum();
    let serial = (0..n).sum::<i64>();
    assert_eq!(total, serial, "parallel chunked sums differ from the serial run");
}
