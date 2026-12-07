//! 绑定宏原型：`#[rua::interface]` + `#[rua::func]` + `RuaObj` 桥。
//!
//! 这一组测的是"Rust 侧的 trait 约束被一颗脚本对象满足"：
//! `process<C: Codec>` 在 Rust 里是泛型，实例化成 `C = RuaObj`；
//! `RuaObj: Codec` 由 `#[rua::interface]` 生成，方法体重入解释器，
//! 按对象 descriptor 找到脚本的 `impl Codec for Point`。
//!
//! 三条断言各守一层：分析期类型串认得 `dyn Trait`、运行期真的调到脚本方法、
//! 没实现 trait 的对象在分析期就被拦。

#![allow(dead_code)]

use std::sync::Arc;

use rua::core::MemoryLoader;
use rua::Compiler;

// ---------------------------------------------------------------------------
// 被导出的 Rust 侧
// ---------------------------------------------------------------------------

#[rua::interface]
trait Codec {
    fn encode(&self, data: &str) -> String;
}

#[rua::func]
fn process<C: Codec>(codec: C, data: &str) -> String {
    format!("[{}]", codec.encode(data))
}

// ---------------------------------------------------------------------------
// 跑一遍脚本
// ---------------------------------------------------------------------------

const SCRIPT: &str = r#"
trait Codec { fn encode(self, data: string) -> string }

struct Point { x: int }

impl Codec for Point {
    fn encode(self, data: string) -> string {
        return "{self.x}:{data}";
    }
}

fn main() -> string {
    let p = Point { x: 7 };
    return __host_process(p, "hi");
}
"#;

/// 分析 + 编译。有诊断就返回 `None`（调用方自己断言）。
fn build(src: &str) -> (Option<Arc<rua::Unit>>, Vec<String>) {
    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = rua::ExternalSymbols::default();
    rua::std::declare(&mut ext);
    // 宏生成的声明：`(宿主名, 参数类型串, 返回类型串)`。
    let (name, params, ret) = __RUA_DECL_PROCESS;
    ext.declare_host_fn_full(name, params, ret);
    let graph = rua::load_module_graph_with("main", &loader, &ext);
    let diags: Vec<String> = graph
        .modules
        .iter()
        .flat_map(|m| m.diagnostics.iter().map(|d| d.message.clone()))
        .collect();
    if !diags.is_empty() {
        return (None, diags);
    }
    let mut cc = Compiler::new(Box::new(loader));
    for h in rua::std::hosts() {
        cc = cc.with_host(h.name, h.params.len());
    }
    cc = cc.with_host(name, params.len());
    let unit = cc
        .compile_graph(&graph)
        .unwrap_or_else(|e| panic!("编译失败：{}", e.message));
    (Some(unit), Vec::new())
}

#[test]
fn stub_text_matches_the_handwritten_trait() {
    // `.ruai` 里那句 trait 声明必须和脚本自己写的形状一致，否则两边对不上。
    // 带 `pub` 是因为 stub 会作为独立模块交给宿主 `use`（同文件的 `trait` 顶层本就可见）。
    let norm = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    assert_eq!(
        norm(__RUA_STUB_CODEC),
        norm("pub trait Codec { fn encode(self, data: string) -> string }"),
        "宏生成的 trait 声明和脚本手写的不是同一个形状"
    );
}

#[test]
fn rust_generic_over_script_object_calls_back_into_the_interpreter() {
    let (unit, diags) = build(SCRIPT);
    assert!(diags.is_empty(), "分析阶段不该有错：{diags:?}");
    let unit = unit.expect("编译产物不该缺");

    let mut vm = rua::Vm::new();
    rua::std::install(&mut vm);
    __rua_install_process(&mut vm);
    vm.attach_unit(Arc::clone(&unit));

    let v = vm.call(&unit, "main::main").expect("运行时不该报错");
    assert_eq!(
        vm.display_value(&v),
        "[7:hi]",
        "桥没把脚本的 `impl Codec for Point` 调到"
    );
}

#[test]
fn an_object_that_does_not_implement_the_trait_is_rejected_at_analysis() {
    let src = r#"
trait Codec { fn encode(self, data: string) -> string }

struct Other { y: int }

fn main() -> string {
    let o = Other { y: 1 };
    return __host_process(o, "hi");
}
"#;
    let (_, diags) = build(src);
    assert!(!diags.is_empty(), "没实现 Codec 的对象不该过分析：{diags:?}");
}

#[test]
fn a_non_object_argument_is_rejected_at_runtime() {
    // 脚本用 `any` 绕过静态检查时，桥自己得拦（`RuaObj::new` 不收非对象）。
    let src = r#"
trait Codec { fn encode(self, data: string) -> string }

fn main() -> string {
    let x: any = 3;
    return __host_process(x, "hi");
}
"#;
    let (unit, _) = build(src);
    let unit = unit.expect("编译产物不该缺");
    let mut vm = rua::Vm::new();
    rua::std::install(&mut vm);
    __rua_install_process(&mut vm);
    vm.attach_unit(Arc::clone(&unit));
    let err = vm.call(&unit, "main::main").unwrap_err();
    assert!(
        err.message.contains("对象"),
        "错误该说清是非对象：{}",
        err.message
    );
}
