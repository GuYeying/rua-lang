//! 容器字段：`Vec<T>` / `HashMap<String, V>` / `BTreeMap<String, V>`。
//!
//! 这三个是"能不能映射"的分水岭。`#[rua::ty]` 生成的代码只有一句
//! `<字段类型 as RuaTy>::to_value`，所以一个 Rust 类型进不进得来脚本，答案就是
//! "有没有这个 impl"：`Vec` 有 → `array<T>`，`HashMap` 有 → `dict<string, V>`，
//! `Vec<Vec<Point>>` 自动成立（递归）。
//!
//! 反例是 `Box<dyn Trait>`：没有也不可能有 impl（胖指针 + 无 `Sized`），
//! 那是引用语义的地盘，值投影到此为止。

#![allow(dead_code)]

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use rua::core::MemoryLoader;
use rua::{Compiler, ExternalSymbols, Vm};

#[rua::ty]
struct Item {
    name: String,
    qty: i64,
}

#[rua::ty]
struct Bag {
    items: Vec<Item>,
    tags: HashMap<String, i64>,
    ordered: BTreeMap<String, i64>,
}

/// 容器进、容器出：`Vec<i64>` → `array<int>`。
#[rua::func(name = "sum_all")]
fn sum_all(xs: Vec<i64>) -> i64 {
    xs.iter().sum()
}

/// 嵌套容器：`Vec<Item>` 的往返。
#[rua::func(name = "total")]
fn total(items: Vec<Item>) -> i64 {
    items.iter().map(|i| i.qty).sum()
}

/// 宿主造一个 `HashMap` 返回给脚本。
#[rua::func(name = "scores")]
fn scores() -> HashMap<String, i64> {
    let mut m = HashMap::new();
    m.insert("a".to_string(), 1);
    m.insert("b".to_string(), 2);
    m
}

/// 整包往返。
#[rua::func(name = "echo")]
fn echo(b: Bag) -> Bag {
    b
}

fn declare(ext: &mut ExternalSymbols) {
    rua::std::declare(ext);
    __rua_ty_Item(ext);
    __rua_ty_Bag(ext);
    for (name, params, ret) in [
        __RUA_DECL_SUM_ALL,
        __RUA_DECL_TOTAL,
        __RUA_DECL_SCORES,
        __RUA_DECL_ECHO,
    ] {
        ext.declare_host_fn_full(name, params, ret);
    }
}

fn run(src: &str) -> String {
    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = ExternalSymbols::default();
    declare(&mut ext);
    let graph = rua::load_module_graph_with("main", &loader, &ext);
    let diags: Vec<String> = graph
        .modules
        .iter()
        .flat_map(|m| m.diagnostics.iter().map(|d| d.message.clone()))
        .collect();
    assert!(diags.is_empty(), "the analysis pass should report nothing: {}", diags.join("; "));
    let mut cc = Compiler::new(Box::new(loader));
    for h in rua::std::hosts() {
        cc = cc.with_host(h.name, h.params.len());
    }
    for (name, params, _) in [
        __RUA_DECL_SUM_ALL,
        __RUA_DECL_TOTAL,
        __RUA_DECL_SCORES,
        __RUA_DECL_ECHO,
    ] {
        cc = cc.with_host(name, params.len());
    }
    let unit = cc
        .with_externals(&ext)
        .compile_graph(&graph)
        .unwrap_or_else(|e| panic!("compilation failed: {}", e.message));
    let mut vm = Vm::new();
    rua::std::install(&mut vm);
    __rua_install_sum_all(&mut vm);
    __rua_install_total(&mut vm);
    __rua_install_scores(&mut vm);
    __rua_install_echo(&mut vm);
    vm.attach_unit(Arc::clone(&unit));
    let v = vm.call(&unit, "main::main").expect("the run should not fail");
    vm.display_value(&v)
}

#[test]
fn vec_field_maps_to_array() {
    // 脚本侧一眼就是数组：`array<int>` 的元素类型来自 `map_ty` 的递归。
    let out = run(
        r#"
fn main() -> int {
    let xs = [1, 2, 3];
    sum_all(xs)
}
"#,
    );
    assert_eq!(out, "6");
}

#[test]
fn nested_struct_in_vec() {
    // `Vec<Item>`：每个元素走 `Item` 自己的 `RuaTy`。
    let out = run(
        r#"
fn main() -> int {
    let items = [Item { name: "a", qty: 2 }, Item { name: "b", qty: 3 }];
    total(items)
}
"#,
    );
    assert_eq!(out, "5");
}

#[test]
fn host_map_becomes_script_dict() {
    let out = run(
        r#"
fn main() -> int {
    let m = scores();
    m["a"] * 10 + m["b"]
}
"#,
    );
    assert_eq!(out, "12");
}

#[test]
fn all_containers_round_trip_through_one_struct() {
    // 三种容器同一个 struct 里来回：脚本造 → 宿主收 → 宿主返回 → 脚本再读。
    let out = run(
        r#"
fn main() -> int {
    let b = Bag {
        items: [Item { name: "x", qty: 4 }],
        tags: #{ "p": 7 },
        ordered: #{ "q": 9 },
    };
    let back = echo(b);
    total(back.items) + back.tags["p"] + back.ordered["q"]
}
"#,
    );
    assert_eq!(out, "20");
}

#[test]
fn script_can_build_a_dict_and_hand_it_over() {
    // 反方向：脚本用 dict 字面量造，宿主按 `HashMap<String, i64>` 收。
    let out = run(
        r#"
fn main() -> int {
    let b = Bag {
        items: [],
        tags: #{ "k": 5 },
        ordered: #{},
    };
    let back = echo(b);
    back.tags["k"]
}
"#,
    );
    assert_eq!(out, "5");
}
