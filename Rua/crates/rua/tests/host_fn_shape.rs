//! 宿主声明的函数形状串：`function(int) -> int`（ADR-020）。
//!
//! 这条测试守的是**宿主声明的类型串**那一段：`declare_host_fn_full` 收的是
//! 字符串，得能从 `type_ref_from_str` 一路解析成静态类型，调用点的实参个数
//! 与类型才查得到。写不出这个串，那条路只能退成 `any`，检查等于没有。
//!
//! 以前这里还有一半是 `c_function(...)`（ADR-069）；运行期 C ABI 整体删除后
//! 只剩 `function(...)` 这一支。

use rua::core::MemoryLoader;
use rua::Compiler;

/// 带一个"返回函数"的宿主函数，返回诊断。
fn diagnostics(src: &str) -> Vec<String> {
    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = rua::ExternalSymbols::default();
    rua::std::declare(&mut ext);
    // 宿主侧的类型串：参数空，返回值是一个 `int(int)`。
    ext.declare_host_fn_full("__test_cb", &[], Some("function(int) -> int"));
    let graph = rua::load_module_graph_with("main", &loader, &ext);
    graph
        .modules
        .iter()
        .flat_map(|m| m.diagnostics.iter().map(|d| d.message.clone()))
        .collect()
}

fn compiles(src: &str) -> bool {
    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = rua::ExternalSymbols::default();
    rua::std::declare(&mut ext);
    ext.declare_host_fn_full("__test_cb", &[], Some("function(int) -> int"));
    let graph = rua::load_module_graph_with("main", &loader, &ext);
    let mut cc = Compiler::new(Box::new(loader));
    cc = cc.with_host("__test_cb", 0);
    cc.compile_graph(&graph).is_ok()
}

const OK: &str = r#"
fn main() -> None {
    let cb: function(int) -> int = __test_cb();
    let n: int = cb(7);
    print(n);
}
"#;

#[test]
fn host_ret_type_string_parses_into_a_function_shape() {
    let d = diagnostics(OK);
    assert!(d.is_empty(), "the host `function(...)` string did not parse: {d:?}");
    assert!(compiles(OK), "the call site does not pass codegen");
}

#[test]
fn call_site_on_a_shaped_function_value_is_checked() {
    let d = diagnostics(
        r#"
fn main() -> None {
    let cb: function(int) -> int = __test_cb();
    cb("7");
}
"#,
    );
    assert!(!d.is_empty(), "a wrong argument type should be reported: {d:?}");

    let d = diagnostics(
        r#"
fn main() -> None {
    let cb: function(int) -> int = __test_cb();
    cb(7, 8);
}
"#,
    );
    assert!(!d.is_empty(), "an extra argument should be reported: {d:?}");

    let d = diagnostics(
        r#"
fn main() -> None {
    let cb: function(int) -> int = __test_cb();
    let s: string = cb(7);
}
"#,
    );
    assert!(!d.is_empty(), "the return type is int, not string: {d:?}");
}

#[test]
fn an_unshaped_function_still_accepts_a_shaped_one() {
    // `function` 只要求"是函数"：形状是更细的信息，丢掉它不算不兼容。
    let d = diagnostics(
        r#"
fn main() -> None {
    let cb: function(int) -> int = __test_cb();
    let f: function = cb;
    print(f);
}
"#,
    );
    assert!(d.is_empty(), "a shaped value should be assignable to an unshaped one: {d:?}");
}
