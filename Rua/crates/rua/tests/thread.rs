//! `std.thread`：显式线程池（ADR-066）。
//!
//! 守四件事，每一条都对应一个"要么静默算错、要么死锁"的可能：
//!
//! 1. 并行分块的结果 == 串行（语义没分叉）；
//! 2. 嵌套 `spawn` 被拦住（否则 N 个任务互相等 = 死锁）；
//! 3. 宿主没交底 `Arc<Unit>` 时明确报错（否则 worker 拿着借来的指针跑）；
//! 4. 实参里带 `function` / `object` 时**提交时**就报错（否则 worker 崩在一半）。
//!
//! 整份文件测的就是 `std.thread`，关掉 `thread` feature 之后它没有可跑的东西，
//! 所以按 crate 门控而不是逐条 `#[cfg]`。
#![cfg(feature = "thread")]

use std::sync::Arc;

use rua::core::MemoryLoader;
use rua::{Compiler, Value, Vm};

const SRC: &str = r#"
use std::thread;

fn sum(lo: int, hi: int) -> int {
    let i = lo;
    let acc = 0;
    while i < hi {
        acc = acc + i;
        i = i + 1;
    }
    return acc;
}

fn noisy(n: int) -> int {
    print("worker {n}");
    return n * 2;
}

fn nested(n: int) -> int {
    let inner = thread::spawn(sum, [0, 10]);
    // `join` 的静态类型是 any：进 `int` 要显式断言（ADR-025）。
    return thread::join(inner) as int;
}

fn takes_fn(f: any, n: int) -> int {
    return n;
}

fn main() {
    print("ok");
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
    assert!(errors.is_empty(), "the analysis pass already failed: {errors:?}");
    let mut cc = Compiler::new(Box::new(loader));
    for h in rua::std::hosts() {
        cc = cc.with_host(h.name, h.params.len());
    }
    cc.compile_graph(&graph).expect("compilation failed")
}

fn vm_for(unit: &Arc<rua::Unit>) -> Vm {
    let mut vm = Vm::new();
    rua::std::install(&mut vm);
    vm.attach_unit(Arc::clone(unit));
    vm
}

fn call(vm: &mut Vm, unit: &rua::Unit, name: &str, args: Vec<Value>) -> Result<Value, rua::RuaError> {
    let idx = Vm::find(unit, name).unwrap_or_else(|| panic!("cannot find {name}"));
    vm.run(unit, idx, args)
}

#[test]
fn parallel_sum_matches_serial() {
    let unit = unit_of(SRC);
    let mut vm = vm_for(&unit);

    // 串行
    let serial = call(&mut vm, &unit, "main::sum", vec![Value::Int(0), Value::Int(400_000)])
        .expect("the serial run failed");
    let serial = match serial {
        Value::Int(n) => n,
        other => panic!("should be int, got {:?}", other.kind()),
    };

    // 并行：四块，join 回来相加（结果过 Wire，再喂给一个脚本里的加法）
    let script = unit_of(
        r#"
use std::thread;
fn sum(lo: int, hi: int) -> int {
    let i = lo; let acc = 0;
    while i < hi { acc = acc + i; i = i + 1; }
    return acc;
}
fn main() {
    let a = thread::spawn(sum, [0, 100000]);
    let b = thread::spawn(sum, [100000, 200000]);
    let c = thread::spawn(sum, [200000, 300000]);
    let d = thread::spawn(sum, [300000, 400000]);
    print(thread::join(a) + thread::join(b) + thread::join(c) + thread::join(d));
}
"#,
    );
    let mut vm2 = Vm::new();
    rua::std::install(&mut vm2);
    vm2.attach_unit(Arc::clone(&script));
    let buf = Arc::new(std::sync::Mutex::new(String::new()));
    let sink = Arc::clone(&buf);
    vm2.set_output(move |s| {
        sink.lock().unwrap().push_str(&format!("{s}\n"));
    });
    let out = call(&mut vm2, &script, "main::main", vec![]).expect("the parallel run failed");
    assert!(matches!(out, Value::None), "main should return nothing");
    let printed = buf.lock().unwrap().trim().to_string();
    assert_eq!(printed, serial.to_string(), "the parallel chunk sums differ from the serial one");
}

#[test]
fn worker_output_is_forwarded() {
    let unit = unit_of(SRC);
    let mut vm = vm_for(&unit);
    let buf = Arc::new(std::sync::Mutex::new(String::new()));
    let sink = Arc::clone(&buf);
    vm.set_output(move |s| {
        sink.lock().unwrap().push_str(&format!("{s}\n"));
    });

    let script = unit_of(
        r#"
use std::thread;
fn noisy(n: int) -> int {
    print("worker {n}");
    return n * 2;
}
fn main() {
    let h = thread::spawn(noisy, [21]);
    print(thread::join(h));
    print(thread::join(h));
}
"#,
    );
    let mut vm2 = vm_for(&script);
    let buf2 = Arc::new(std::sync::Mutex::new(String::new()));
    let sink2 = Arc::clone(&buf2);
    vm2.set_output(move |s| {
        sink2.lock().unwrap().push_str(&format!("{s}\n"));
    });
    call(&mut vm2, &script, "main::main", vec![]).expect("the run failed");
    let printed = buf2.lock().unwrap().clone();
    // worker 的输出由主线程补打，join 幂等 → 42 出现两次。
    assert_eq!(printed, "worker 21\n42\n42\n");
}

#[test]
fn nested_spawn_is_rejected() {
    // 关键：`nested` 必须**自己作为任务**跑起来才触发禁令 —— 在主线程里
    // 调 `nested` 是合法嵌套（外层根本没占 worker），会正常算出 45。
    let script = unit_of(
        r#"
use std::thread;
fn sum(lo: int, hi: int) -> int {
    let i = lo; let acc = 0;
    while i < hi { acc = acc + i; i = i + 1; }
    return acc;
}
fn nested(n: int) -> int {
    let inner = thread::spawn(sum, [0, 10]);
    return thread::join(inner) as int;
}
fn main() {
    let h = thread::spawn(nested, [1]);
    print(thread::join(h));
}
"#,
    );
    let mut vm = vm_for(&script);
    let idx = Vm::find(&script, "main::main").unwrap();
    let err = vm.run(&script, idx, vec![]).expect_err("spawn inside a task must fail");
    let msg = err.to_string();
    assert!(msg.contains("a task cannot spawn"), "got: {msg}");
}

#[test]
fn spawn_without_unit_is_rejected() {
    // 刻意不 attach_unit：宿主没交底，worker 就不该拿到任何东西。
    let mut vm = Vm::new();
    rua::std::install(&mut vm);
    let script = unit_of(
        r#"
use std::thread;
fn one(n: int) -> int { return n; }
fn main() { let h = thread::spawn(one, [1]); print(thread::join(h)); }
"#,
    );
    let idx = Vm::find(&script, "main::main").unwrap();
    let err = vm.run(&script, idx, vec![]).expect_err("without attach_unit it must fail");
    assert!(
        err.to_string().contains("attach_unit"),
        "got: {}",
        err.to_string()
    );
}

#[test]
fn fn_argument_is_rejected_at_submit() {
    let script = unit_of(
        r#"
use std::thread;
fn one(n: int) -> int { return n; }
fn takes_fn(f: any, n: int) -> int { return n; }
fn main() { let h = thread::spawn(one, [takes_fn]); print(thread::join(h)); }
"#,
    );
    let mut vm2 = vm_for(&script);
    let idx = Vm::find(&script, "main::main").unwrap();
    let err = vm2.run(&script, idx, vec![]).expect_err("a function cannot be passed as an argument");
    assert!(
        err.to_string().contains("cannot cross threads"),
        "got: {}",
        err.to_string()
    );
    // 顺带确认 Wire 的拒绝面在这里生效（不是别的原因崩的）。
    assert!(matches!(
        Vm::new().to_wire(&Value::Func(rua::core::FuncRef(0))),
        Err(_)
    ));
}

/// 句柄"可达所以活着"：值留在脚本变量里，跨几十次 GC 仍能 join。
#[test]
fn live_handle_survives_gc() {
    let script = unit_of(
        r#"
use std::thread;
fn one(n: int) -> int { return n + 1; }
fn main() {
    let h = thread::spawn(one, [41]);
    // 攒一堆垃圾，把 GC 逼起来；h 在变量里，是根。
    let i = 0;
    let keep = 0;
    while i < 20000 {
        let junk = [i, i + 1, i + 2];
        keep = keep + junk.len();
        i = i + 1;
    }
    print(thread::join(h));
}
"#,
    );
    let mut vm2 = vm_for(&script);
    let buf = Arc::new(std::sync::Mutex::new(String::new()));
    let sink = Arc::clone(&buf);
    vm2.set_output(move |s| {
        sink.lock().unwrap().push_str(&format!("{s}\n"));
    });
    call(&mut vm2, &script, "main::main", vec![]).expect("the run failed");
    assert_eq!(buf.lock().unwrap().trim(), "42");
    assert!(vm2.gc_runs() > 0, "the GC should really have run");
}
