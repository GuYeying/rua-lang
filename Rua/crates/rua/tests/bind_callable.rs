//! 持久化 Callable：`Vm::pin_callable` / `Vm::call_callable` / `ScriptCallable`。
//!
//! 验证闭包捕获环境与普通函数值都能长期挂根、跨 GC 调用、RAII 释放，
//! 以及重新 `attach_unit` 后旧句柄报 `StaleObject`。

use std::sync::Arc;

use rua::core::MemoryLoader;
use rua::{Compiler, ErrorKind, ExternalSymbols, Value, Vm};

fn compile(src: &str) -> Arc<rua::Unit> {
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
    assert!(diags.is_empty(), "analysis failed: {diags:?}");
    let mut cc = Compiler::new(Box::new(loader));
    for h in rua::std::hosts() {
        cc = cc.with_host(h.name, h.params.len());
    }
    cc.compile_graph(&graph)
        .unwrap_or_else(|e| panic!("compile failed: {}", e.message))
}

fn make_vm(unit: &Arc<rua::Unit>) -> Vm {
    let mut vm = Vm::new();
    rua::std::install(&mut vm);
    vm.attach_unit(Arc::clone(unit));
    vm
}

fn find(unit: &rua::Unit, name: &str) -> usize {
    Vm::find(unit, name).unwrap_or_else(|| panic!("missing function {name}"))
}

fn int(v: Value) -> i64 {
    match v {
        Value::Int(i) => i,
        other => panic!("expected int, got {:?}", other.kind()),
    }
}

const SRC: &str = r#"
fn add(a: int, b: int) -> int { a + b }

fn make_adder(base: int) -> any {
    return |by: int| -> int { base + by };
}

fn get_add() -> any {
    return add;
}
"#;

#[test]
fn closure_survives_gc_clone_and_raii_release() {
    let unit = compile(SRC);
    let mut vm = make_vm(&unit);
    let mk = find(&unit, "main::make_adder");
    let closure = vm.run(&unit, mk, vec![Value::Int(10)]).unwrap();
    let cb = vm.pin_callable(closure).expect("pin closure");
    assert_eq!(vm.pinned_object_count(), 1);

    vm.collect();
    vm.collect();
    assert_eq!(vm.pinned_object_count(), 1, "GC 不能回收根表里的闭包");
    assert_eq!(
        int(vm.call_callable(&cb, &[Value::Int(5)]).unwrap()),
        15,
        "捕获环境 base=10 仍在"
    );

    let cb2 = cb.clone();
    drop(cb);
    assert_eq!(vm.pinned_object_count(), 1, "clone 共享同一个根");
    assert_eq!(
        int(vm.call_callable(&cb2, &[Value::Int(7)]).unwrap()),
        17
    );
    drop(cb2);
    vm.collect();
    assert_eq!(vm.pinned_object_count(), 0, "最后副本释放后根归零");
}

#[test]
fn plain_function_value_is_callable_and_wrong_arity_is_error() {
    let unit = compile(SRC);
    let mut vm = make_vm(&unit);
    let get_add = find(&unit, "main::get_add");
    let fv = vm.run(&unit, get_add, Vec::new()).unwrap();
    let add = vm.pin_callable(fv).expect("pin function value");
    vm.collect();
    assert_eq!(
        int(vm.call_callable(&add, &[Value::Int(3), Value::Int(4)]).unwrap()),
        7
    );
    let err = vm.call_callable(&add, &[Value::Int(3)]).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Arity, "{err}");
}

#[test]
fn pin_callable_with_arity_checks_declared_parameter_count() {
    let unit = compile(SRC);
    let mut vm = make_vm(&unit);
    let get_add = find(&unit, "main::get_add");
    let fv = vm.run(&unit, get_add, Vec::new()).unwrap();
    let cb = vm
        .pin_callable_with_arity(fv.clone(), 2)
        .expect("两个参数匹配")
        .into_typed::<(i64, i64), i64>();
    assert_eq!(
        int(vm.call_callable(&cb, &[Value::Int(4), Value::Int(6)]).unwrap()),
        10
    );
    let err = vm.pin_callable_with_arity(fv, 1).unwrap_err();
    assert_eq!(err.kind, ErrorKind::TypeMismatch, "{err}");
    assert!(
        err.message.contains("expected a function with 1 parameter(s), found 2"),
        "{err}"
    );
}

#[test]
fn callable_rejects_non_callable_and_stale_after_reattach() {
    let unit = compile(SRC);
    let mut vm = make_vm(&unit);
    let err = vm.pin_callable(Value::Int(7)).unwrap_err();
    assert_eq!(err.kind, ErrorKind::TypeMismatch, "{err}");

    let mk = find(&unit, "main::make_adder");
    let closure = vm.run(&unit, mk, vec![Value::Int(1)]).unwrap();
    let cb = vm.pin_callable(closure).unwrap();
    assert_eq!(
        int(vm.call_callable(&cb, &[Value::Int(2)]).unwrap()),
        3
    );
    vm.attach_unit(Arc::clone(&unit));
    let err = vm.call_callable(&cb, &[Value::Int(2)]).unwrap_err();
    assert_eq!(err.kind, ErrorKind::StaleObject, "{err}");
}
