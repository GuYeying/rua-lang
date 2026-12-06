//! `std.ctypes` 的运行期（ADR-070）：load 一张库、拿符号、按签名调。
//!
//! 守四件事：
//!
//! 1. **真的跳进机器码**：`abs(-7)` 是 7，`strlen("hello")` 是 5 —— 这两条
//!    能同时过，说明整数与 `cstring` 两种封送都对。
//! 2. **越界在调之前就报**：`c_int` 位置递 `3e9` 不能静默截断。
//! 3. **错的地方报得出来**：符号不在库里、签名写歪、句柄是编的。
//! 4. **`c_function` 值不能跨线程**：`Wire` 明确拒绝（ADR-065）。
//!
//! 库名按平台选：Windows 用 `msvcrt.dll`，其他平台用 `libc.so.6` / 各自的
//! libc。测试只依赖 `abs` / `strlen` 这种哪都有、签名稳定的函数。

#![cfg(feature = "ctypes")]

use std::sync::Arc;

use rua::core::MemoryLoader;
use rua::{Compiler, Vm};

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
    assert!(errors.is_empty(), "分析阶段就错了：{errors:?}");
    let mut cc = Compiler::new(Box::new(loader));
    for h in rua::std::hosts() {
        cc = cc.with_host(h.name, h.params.len());
    }
    cc.compile_graph(&graph).expect("编译失败")
}

fn run(src: &str) -> Result<Vec<String>, String> {
    let unit = unit_of(src);
    let mut vm = Vm::new();
    rua::std::install(&mut vm);
    vm.attach_unit(Arc::clone(&unit));
    let buf = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let sink = Arc::clone(&buf);
    vm.set_output(move |s| sink.lock().unwrap().push(s.to_string()));
    let idx = Vm::find(&unit, "main::main").expect("找不到入口");
    match vm.run(&unit, idx, Vec::new()) {
        Ok(_) => Ok(buf.lock().unwrap().clone()),
        Err(e) => Err(e.message),
    }
}

/// 这个平台上 `abs` / `strlen` 在哪张库里。
fn libc_name() -> &'static str {
    if cfg!(windows) {
        "msvcrt.dll"
    } else if cfg!(target_os = "macos") {
        "libSystem.B.dylib"
    } else {
        "libc.so.6"
    }
}

#[test]
fn calls_into_the_c_runtime() {
    let src = format!(
        r#"
use std::ctypes;

fn main() {{
    let h = ctypes::load("{lib}") as int;
    let abs: c_function(c_int) -> c_int = ctypes::symbol(h, "abs", "i32(i32)");
    print(abs(-7));
    print(abs(7));
    let strlen: c_function(c_string) -> c_size_t = ctypes::symbol(h, "strlen", "size_t(cstring)");
    print(strlen("hello"));
    print(strlen(""));
    return;
}}
"#,
        lib = libc_name()
    );
    let out = run(&src).expect("调用失败");
    assert_eq!(out, vec!["7", "7", "5", "0"], "封送不对：{out:?}");
}

#[test]
fn a_missing_library_gives_none() {
    let src = r#"
use std::ctypes;

fn main() {
    print(ctypes::load("no_such_library_rua_xyz.dll") == None);
    return;
}
"#;
    let out = run(src).expect("`load` 不该抛");
    assert_eq!(out, vec!["true"]);
}

#[test]
fn a_missing_symbol_says_so() {
    let src = format!(
        r#"
use std::ctypes;

fn main() {{
    let h = ctypes::load("{lib}") as int;
    let f = ctypes::symbol(h, "no_such_symbol_rua_xyz", "void()");
    return;
}}
"#,
        lib = libc_name()
    );
    let e = run(&src).expect_err("符号不在库里要报");
    assert!(e.contains("no_such_symbol_rua_xyz"), "{e}");
}

#[test]
fn a_bad_signature_is_rejected_before_any_call() {
    let src = format!(
        r#"
use std::ctypes;

fn main() {{
    let h = ctypes::load("{lib}") as int;
    let f = ctypes::symbol(h, "abs", "i32(i32");
    return;
}}
"#,
        lib = libc_name()
    );
    let e = run(&src).expect_err("签名写歪要报");
    assert!(e.contains("括号不配对") || e.contains("签名"), "{e}");
}

#[test]
fn an_out_of_range_c_int_is_caught_before_the_call() {
    let src = format!(
        r#"
use std::ctypes;

fn main() {{
    let h = ctypes::load("{lib}") as int;
    let abs: c_function(c_int) -> c_int = ctypes::symbol(h, "abs", "i32(i32)");
    print(abs(-7));
    print(abs(3000000000));
    return;
}}
"#,
        lib = libc_name()
    );
    let e = run(&src).expect_err("3e9 装不进 c_int，不能静默截断");
    assert!(e.contains("越界"), "{e}");
}

#[test]
fn a_c_function_cannot_cross_threads() {
    // 直接对 `Value::CFunc` 走 `to_wire`：这是"扔给池线程"的唯一通路（ADR-065）。
    let src = format!(
        r#"
use std::ctypes;

fn main() {{
    let h = ctypes::load("{lib}") as int;
    let abs: c_function(c_int) -> c_int = ctypes::symbol(h, "abs", "i32(i32)");
    return;
}}
"#,
        lib = libc_name()
    );
    let unit = unit_of(&src);
    let mut vm = Vm::new();
    rua::std::install(&mut vm);
    vm.attach_unit(Arc::clone(&unit));
    let idx = Vm::find(&unit, "main::main").expect("找不到入口");
    vm.run(&unit, idx, Vec::new()).expect("跑 main 失败");
    // 随便造一个句柄，让 `main` 里的 `abs` 留在堆上不好拿；改用一个直接的值：
    let f = rua::Value::CFunc(rua::core::CFuncRef(0));
    let e = vm.to_wire(&f).expect_err("C 指针不该过 `Wire`");
    assert!(e.message.contains("c_function"), "{}", e.message);
}

// ── 静态侧：注释管的那一半 ────────────────────────────────────────

fn diagnostics(src: &str) -> Vec<String> {
    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = rua::ExternalSymbols::default();
    rua::std::declare(&mut ext);
    rua::load_module_graph_with("main", &loader, &ext)
        .modules
        .iter()
        .flat_map(|m| m.diagnostics.iter().map(|d| d.message.clone()))
        .collect()
}

#[test]
fn the_annotation_checks_the_call_site() {
    let src = format!(
        r#"
use std::ctypes;

fn main() {{
    let h = ctypes::load("{lib}") as int;
    let abs: c_function(c_int) -> c_int = ctypes::symbol(h, "abs", "i32(i32)");
    abs(1, 2);
    abs("x");
    let g: function = abs;
    return;
}}
"#,
        lib = libc_name()
    );
    let d = diagnostics(&src);
    assert!(d.iter().any(|m| m.contains("需要 1 个参数")), "{d:?}");
    assert!(d.iter().any(|m| m.contains("参数类型不匹配")), "{d:?}");
    assert!(d.iter().any(|m| m.contains("c_function(int) -> int")), "{d:?}");
}