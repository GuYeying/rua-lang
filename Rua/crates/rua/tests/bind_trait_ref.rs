//! 宿主签名引用了一个没导出的 trait：必须在分析入口就报，而且报在宿主那一行。
//!
//! 宏那条路径上 Rust 编译期先拦（`RuaObj: Codec` 不成立），所以这道核对服务的是
//! 手工 `declare_host_fn_full` / `declare_builtin_method` 写字符串的入口 —— 那是
//! 唯一没人兜底的地方。

use rua::ExternalSymbols;
use rua::core::MemoryLoader;

fn diags_for(src: &str, decl: impl FnOnce(&mut ExternalSymbols)) -> Vec<String> {
    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = ExternalSymbols::default();
    rua::std::declare(&mut ext);
    decl(&mut ext);
    let graph = rua::load_module_graph_with("main", &loader, &ext);
    graph
        .modules
        .iter()
        .flat_map(|m| m.diagnostics.iter().map(|d| d.message.clone()))
        .collect()
}

const MAIN: &str = "fn main() -> int { 0 }";

fn no_export(decl: impl FnOnce(&mut ExternalSymbols)) -> Vec<String> {
    diags_for(MAIN, decl)
}

fn with_codec(decl: impl FnOnce(&mut ExternalSymbols)) -> Vec<String> {
    diags_for(MAIN, |ext| {
        ext.declare_trait("Codec", &[("encode", &["string"], Some("string"))]);
        decl(ext);
    })
}

#[test]
fn the_baseline_has_no_diagnostics() {
    // 这条也顺手守着别的用例：标准库自己不该带没导出的 `dyn`
    assert_eq!(no_export(|_| {}), Vec::<String>::new());
}

#[test]
fn a_parameter_of_dyn_trait_is_reported() {
    let d = no_export(|ext| ext.declare_host_fn_full("h", &["dyn Codec"], None));
    assert_eq!(d.len(), 1, "{d:?}");
    assert!(d[0].contains("`h` 的参数 1"), "{}", d[0]);
    assert!(d[0].contains("trait `Codec` 没有导出"), "{}", d[0]);
}

#[test]
fn a_return_type_of_dyn_trait_is_reported() {
    let d = no_export(|ext| ext.declare_host_fn_full("h", &[], Some("dyn Codec")));
    assert_eq!(d.len(), 1, "{d:?}");
    assert!(d[0].contains("`h` 的返回值"), "{}", d[0]);
    assert!(d[0].contains("trait `Codec` 没有导出"), "{}", d[0]);
}

#[test]
fn a_dyn_trait_inside_a_container_is_reported() {
    let d = no_export(|ext| ext.declare_host_fn_full("h", &["array<dyn Codec>"], None));
    assert_eq!(d.len(), 1, "{d:?}");
    assert!(d[0].contains("trait `Codec` 没有导出"), "{}", d[0]);

    let d = no_export(|ext| ext.declare_host_fn_full("h", &["dict<string, dyn Codec>"], None));
    assert_eq!(d.len(), 1, "{d:?}");
    assert!(d[0].contains("trait `Codec` 没有导出"), "{}", d[0]);
}

#[test]
fn a_method_parameter_of_dyn_trait_is_reported() {
    let d = no_export(|ext| ext.declare_builtin_method("int", "take", &["dyn Codec"], None));
    assert_eq!(d.len(), 1, "{d:?}");
    assert!(d[0].contains("`int::take` 的参数 1"), "{}", d[0]);
    assert!(d[0].contains("trait `Codec` 没有导出"), "{}", d[0]);
}

#[test]
fn a_trailing_question_mark_points_at_the_bad_string_not_at_a_trait() {
    // `dyn Codec?` 脚本侧连 parser 都过不去（`?` 只能跟在完整类型后面），
    // 报"trait `Codec?` 没有导出"会把宿主引到一个不存在的名字上。
    let d = no_export(|ext| ext.declare_host_fn_full("h", &["dyn Codec?"], None));
    assert_eq!(d.len(), 1, "{d:?}");
    assert!(d[0].contains("不是合法类型"), "{}", d[0]);
    assert!(!d[0].contains("没有导出"), "{}", d[0]);
}

#[test]
fn one_missing_trait_is_reported_once() {
    let d = no_export(|ext| {
        ext.declare_host_fn_full("h", &["dyn Codec", "array<dyn Codec>"], Some("dyn Codec"));
        ext.declare_builtin_method("int", "take", &["dyn Codec"], None);
    });
    assert_eq!(d.len(), 1, "{d:?}");
}

#[test]
fn an_exported_trait_satisfies_every_position() {
    let d = with_codec(|ext| {
        ext.declare_host_fn_full(
            "h",
            &["dyn Codec", "array<dyn Codec>", "dict<string, dyn Codec>"],
            Some("dyn Codec"),
        );
        ext.declare_builtin_method("int", "take", &["dyn Codec"], Some("dyn Codec"));
    });
    assert_eq!(d, Vec::<String>::new());
}

#[test]
fn a_trait_declared_by_the_script_counts() {
    let src = "trait Codec {\n    fn encode(self, data: string) -> string\n}\n\nfn main() -> int { 0 }\n";
    let d = diags_for(src, |ext| {
        ext.declare_host_fn_full("h", &["dyn Codec"], None);
    });
    assert_eq!(d, Vec::<String>::new());
}
