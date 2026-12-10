//! `#[rua::impls] impl Trait for T`：Rust 侧已经写好的一份实现，直接导出成 `T` 的方法。
//!
//! 以前这里只收固有 `impl`，`impl Codec for Enc` 会被明确拒收 —— 想让脚本调到
//! 那几个方法，只能再抄一遍 `impl Enc { fn encode(..) }`。同一个方法两份实现，
//! 迟早对不上。现在 trait impl 里的方法按 `T` 导出，调用形式是
//! `<T as Trait>::m`（不依赖 `T::m` 的内联可见性）。
//!
//! 同一类型可以既有固有 impl 又有 trait impl：两者的注册函数、安装函数、清单名
//! 都带 trait 后缀，不会撞。

use std::sync::Arc;

use rua::Compiler;
use rua::ExternalSymbols;
use rua::core::MemoryLoader;

#[rua::module(name = "demo")]
mod demo {
    #[rua::interface]
    pub trait Codec {
        fn encode(&self, tag: &str) -> String;
    }

    #[rua::ty]
    pub struct Enc {
        pub n: i64,
    }

    // 先写 trait impl，再写固有 impl —— 顺序不该影响结果。
    #[rua::impls]
    impl Codec for Enc {
        fn encode(&self, tag: &str) -> String {
            format!("{}{}", self.n, tag)
        }
    }

    #[rua::impls]
    impl Enc {
        fn bump(&self) -> i64 {
            self.n + 1
        }
    }
}

fn declared() -> ExternalSymbols {
    let mut ext = ExternalSymbols::default();
    rua::std::declare(&mut ext);
    __rua_demo_declare(&mut ext);
    ext
}

#[test]
fn both_manifests_are_separate_and_carry_the_prefixed_type() {
    // 模块那一份收两种 impl 的方法
    assert_eq!(
        __RUA_METHODS_DEMO,
        [("demo::Enc", "encode"), ("demo::Enc", "bump")].as_slice()
    );
    // 每个 impl 自己那一份只含自己的方法
    assert_eq!(
        demo::__RUA_METHODS_ENC_CODEC,
        [("demo::Enc", "encode")].as_slice()
    );
    assert_eq!(demo::__RUA_METHODS_ENC, [("demo::Enc", "bump")].as_slice());
}

#[test]
fn a_trait_impl_method_is_registered_as_a_method_of_the_type() {
    let ext = declared();
    assert!(
        ext.builtin_methods
            .contains_key(&("demo::Enc".to_string(), "encode".to_string())),
        "encode from the trait impl is not attached to demo::Enc"
    );
    assert!(
        ext.builtin_methods
            .contains_key(&("demo::Enc".to_string(), "bump".to_string()))
    );
}

#[test]
fn the_script_calls_both_kinds_of_method_on_the_same_object() {
    let src = r#"
mod demo { struct Enc { n: int } }

fn main() -> int {
    let e = demo::Enc { n: 7 };
    let s = e.encode("!");
    return s.len() * 100 + e.bump();
}
"#;
    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let ext = declared();
    let graph = rua::load_module_graph_with("main", &loader, &ext);
    let diags: Vec<String> = graph
        .modules
        .iter()
        .flat_map(|m| m.diagnostics.iter().map(|d| d.message.clone()))
        .collect();
    assert!(diags.is_empty(), "the analysis pass should report nothing: {diags:?}");

    let mut cc = Compiler::new(Box::new(loader));
    for h in rua::std::hosts() {
        cc = cc.with_host(h.name, h.params.len());
    }
    cc = cc
        .with_hosts(__RUA_HOSTS_DEMO)
        .with_type_methods(__RUA_METHODS_DEMO);
    let unit = cc.compile_graph(&graph).expect("compilation should not fail");

    let mut vm = rua::Vm::new();
    rua::std::install(&mut vm);
    __rua_demo_install(&mut vm);
    vm.attach_unit(Arc::clone(&unit));

    let v = vm.call(&unit, "main::main").expect("the run should not fail");
    // "7!" → 2；2*100 + 8 = 208
    assert_eq!(vm.display_value(&v), "208");
}
