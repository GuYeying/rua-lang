//! 宿主类型重名。
//!
//! `#[rua::module]` 会给 `#[rua::ty]` / `#[rua::impls]` 的类型名加上模块前缀
//! （`a` 里的 `P` 导出成 `a::P`），所以两个平级模块各导出 `P` 天然不冲突，
//! 脚本侧写 `mod a { struct P }` + `a::P { … }` 就能各用各的。
//!
//! 剩下会撞的只有同一份脚本名被声明两次 —— proc macro 之间看不见彼此，
//! 只能在 `ExternalSymbols` 这一层发现，所以这里赌**声明期就停**。

#![allow(dead_code)]

use std::sync::Arc;

use rua::Compiler;
use rua::ExternalSymbols;
use rua::core::MemoryLoader;

#[rua::module(name = "a")]
mod a {
    #[rua::ty]
    pub struct P {
        pub x: i64,
    }

    #[rua::impls]
    impl P {
        fn get(&self) -> i64 {
            self.x
        }
    }
}

#[rua::module(name = "b")]
mod b {
    #[rua::ty]
    pub struct P {
        pub y: i64,
    }

    #[rua::impls]
    impl P {
        fn get(&self) -> i64 {
            self.y
        }
    }
}

#[test]
fn two_modules_exporting_the_same_type_name_get_distinct_prefixed_names() {
    let mut ext = ExternalSymbols::default();
    __rua_a_declare(&mut ext);
    __rua_b_declare(&mut ext);
    assert!(ext.structs.contains_key("a::P"));
    assert!(ext.structs.contains_key("b::P"));
    assert!(!ext.structs.contains_key("P"));
}

#[test]
#[should_panic(expected = "conflicting host exports")]
fn declaring_the_same_script_name_twice_stops_at_declare() {
    let mut ext = ExternalSymbols::default();
    __rua_a_declare(&mut ext);
    __rua_a_declare(&mut ext);
}

#[test]
#[should_panic(expected = "conflicting host exports")]
fn a_hand_written_name_colliding_with_a_module_type_stops_at_declare() {
    let mut ext = ExternalSymbols::default();
    ext.declare_struct("a::P", &[("x", "int")]);
    __rua_a_declare(&mut ext);
}

/// 同一份脚本代码里 `a::P` 与 `b::P` 各带各的字段和方法，互不覆盖。
#[test]
fn both_prefixed_types_are_usable_in_one_script() {
    let src = r#"
mod a { struct P { x: int } }
mod b { struct P { y: int } }

fn main() -> int {
    let p = a::P { x: 3 };
    let q = b::P { y: 4 };
    return p.get() * 10 + q.get();
}
"#;
    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = ExternalSymbols::default();
    rua::std::declare(&mut ext);
    __rua_a_declare(&mut ext);
    __rua_b_declare(&mut ext);
    assert_eq!(
        __RUA_METHODS_A,
        [("a::P", "get")].as_slice(),
        "the module prefix should be written into the method list"
    );
    assert_eq!(__RUA_METHODS_B, [("b::P", "get")].as_slice());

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
    cc = cc.with_type_methods(__RUA_METHODS_A).with_type_methods(__RUA_METHODS_B);
    let unit = cc.compile_graph(&graph).expect("compilation should not fail");

    let mut vm = rua::Vm::new();
    rua::std::install(&mut vm);
    __rua_a_install(&mut vm);
    __rua_b_install(&mut vm);
    vm.attach_unit(Arc::clone(&unit));

    let v = vm.call(&unit, "main::main").expect("the run should not fail");
    assert_eq!(vm.display_value(&v), "34");
}
