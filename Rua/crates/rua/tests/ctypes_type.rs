//! `c_function(...)` 注释类型（ADR-069）：只到静态检查与发码，不带运行期。
//!
//! 这条测试守的是**宿主声明的类型串**那一段：`ctypes::symbol` 的返回类型要写成
//! `c_function(c_int, c_string) -> c_int`，这个串得能从 `declare_host_fn_full`
//! 一路解析成静态类型，调用点的实参个数与类型才查得到。写不出这个串，那条路
//! 只能退成 `any`，检查等于没有。

use rua::core::MemoryLoader;
use rua::Compiler;

/// 带一个"返回 C 函数指针"的宿主函数，返回诊断。
fn diagnostics(src: &str) -> Vec<String> {
    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = rua::ExternalSymbols::default();
    rua::std::declare(&mut ext);
    // 宿主侧的类型串：参数空，返回值是一个 `int(int, const char*)`。
    ext.declare_host_fn_full(
        "__test_symbol",
        &[],
        Some("c_function(c_int, c_string) -> c_int"),
    );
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
    ext.declare_host_fn_full(
        "__test_symbol",
        &[],
        Some("c_function(c_int, c_string) -> c_int"),
    );
    let graph = rua::load_module_graph_with("main", &loader, &ext);
    let mut cc = Compiler::new(Box::new(loader));
    cc = cc.with_host("__test_symbol", 0);
    cc.compile_graph(&graph).is_ok()
}

const OK: &str = r#"
fn main() -> None {
    let atoi: c_function(c_int, c_string) -> c_int = __test_symbol();
    let n: int = atoi(1, "7");
    print(n);
}
"#;

#[test]
fn host_ret_type_string_parses_into_an_extern_shape() {
    let d = diagnostics(OK);
    assert!(d.is_empty(), "宿主的 `c_function(...)` 串没解析对：{d:?}");
    assert!(compiles(OK), "调用点过不了发码");
}

#[test]
fn call_site_on_an_extern_pointer_is_checked() {
    let d = diagnostics(
        r#"
fn main() -> None {
    let atoi: c_function(c_int, c_string) -> c_int = __test_symbol();
    atoi(1);
}
"#,
    );
    assert!(!d.is_empty(), "少一个实参应该报：{d:?}");

    let d = diagnostics(
        r#"
fn main() -> None {
    let atoi: c_function(c_int, c_string) -> c_int = __test_symbol();
    let s: string = atoi(1, "7");
}
"#,
    );
    assert!(!d.is_empty(), "返回类型是 int 不是 string：{d:?}");
}

#[test]
fn an_extern_pointer_is_not_a_rua_function_value() {
    // `function` 可能被交给 `thread::spawn`，C 指针过不了 `Wire`。
    let d = diagnostics(
        r#"
fn main() -> None {
    let atoi: c_function(c_int) -> c_int = __test_symbol();
    let f: function = atoi;
}
"#,
    );
    assert!(!d.is_empty(), "C 指针不该静默变成 function：{d:?}");
}