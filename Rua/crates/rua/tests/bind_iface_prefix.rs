//! `#[rua::module]` 里的 `#[rua::interface]`：trait 名跟着带前缀。
//!
//! 脚本侧的 `mod demo { struct P }` 叫 `demo::P`，`impl demo::Codec for P` 里的
//! trait 同理。两头不齐的话，宿主导出的 trait 在脚本里根本引用不到 —— 只能写裸
//! `Codec`，两个模块各导出一个 `Codec` 时就又回到互相盖住的老问题。

use std::sync::Arc;

use rua::Compiler;
use rua::ExternalSymbols;
use rua::core::MemoryLoader;

#[rua::module(name = "demo")]
mod demo {
    #[rua::interface]
    pub trait Codec {
        fn encode(&self, data: &str) -> String;
    }

    #[rua::ty]
    pub struct Enc {
        pub tag: i64,
    }

    #[rua::func]
    pub fn render(c: &dyn Codec) -> String {
        c.encode("x")
    }
}

/// 函数写在 trait 前面：签名里的 `dyn Codec` 要能归一到 `demo::Codec`。
/// 顺序由宏定（类型与 trait 先注册），不由用户在 `mod` 里的书写顺序定。
#[rua::module(name = "order")]
mod order {
    #[rua::func]
    pub fn early(s: &dyn Shape) -> String {
        s.name()
    }

    #[rua::interface]
    pub trait Shape {
        fn name(&self) -> String;
    }
}

fn declare() -> ExternalSymbols {
    let mut ext = ExternalSymbols::default();
    rua::std::declare(&mut ext);
    __rua_demo_declare(&mut ext);
    __rua_order_declare(&mut ext);
    ext
}

fn diags_of(src: &str) -> Vec<String> {
    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let ext = declare();
    let graph = rua::load_module_graph_with("main", &loader, &ext);
    graph
        .modules
        .iter()
        .flat_map(|m| m.diagnostics.iter().map(|d| d.message.clone()))
        .collect()
}

#[test]
fn the_trait_name_carries_the_module_prefix() {
    let ext = declare();
    assert!(ext.traits.contains_key("demo::Codec"), "the trait name is missing its prefix");
    assert!(!ext.traits.contains_key("Codec"));
    assert!(ext.traits.contains_key("order::Shape"));
}

#[test]
fn a_signature_written_before_the_trait_still_finds_it() {
    // `order::early` 的参数是 `dyn Shape`，声明时 `order::Shape` 还没注册；
    // 宏把 trait 的注册排在前面，所以这里应当是归一到全名、诊断为空。
    let d = diags_of("fn main() -> int { 0 }");
    assert_eq!(d, Vec::<String>::new());
    assert!(__RUA_HOSTS_ORDER.iter().any(|(n, _)| *n == "order::early"));
}

#[test]
fn a_script_impl_of_the_prefixed_trait_passes_and_runs() {
    let src = r#"
use demo::Codec;

struct P { n: int }

impl Codec for P {
    fn encode(self, data: string) -> string { data }
}

fn main() -> int {
    let p = P { n: 1 };
    return p.encode("hi").len();
}
"#;
    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let ext = declare();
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
    cc = cc.with_hosts(__RUA_HOSTS_DEMO).with_hosts(__RUA_HOSTS_ORDER);
    let unit = cc.compile_graph(&graph).expect("compilation should not fail");

    let mut vm = rua::Vm::new();
    rua::std::install(&mut vm);
    __rua_demo_install(&mut vm);
    __rua_order_install(&mut vm);
    vm.attach_unit(Arc::clone(&unit));

    let v = vm.call(&unit, "main::main").expect("the run should not fail");
    assert_eq!(vm.display_value(&v), "2");
}

#[test]
fn the_bare_trait_name_is_no_longer_a_name() {
    // 脚本写裸 `Codec`：宿主那边叫 `demo::Codec`，不存在裸名。
    let d = diags_of(
        "struct P { n: int }\n\nimpl Codec for P {\n    fn encode(self, data: string) -> string { data }\n}\n\nfn main() -> int { 0 }\n",
    );
    assert!(
        d.iter().any(|m| m.contains("Codec")),
        "a bare name must not be taken as demo::Codec: {d:?}"
    );
}
