//! 这一批补进标准库的语言面（ADR-086）：零分配字符串原语 + 容器补全。
//!
//! 都是"真实程序会先碰到的东西"，不是凑数：
//!
//! - `string::count` —— `split("x").len()` 为每一段造一个 `String`，
//!   20 MB 文本就是几十万次分配。这是 `wc` 类负载慢 5× 的唯一根因。
//! - `array.reduce` / `flat_map` —— `map` + `filter` 之外最常写的两条。
//! - `dict.entries` / `merge` —— `keys` / `values` 分开取要求按下标对齐，
//!   中间只要 `remove` 过一次那个假设就悄悄错了。
//!
//! 加内建方法要同步**四处**，漏一处就是"编译过了、运行说没这个方法"
//! （这次真的踩了）：`BUILTIN_METHODS` 符号预登记、分析器的
//! `container_method`、VM 的 `array_method` / `dict_method`、std 的
//! `STRING_HOSTS` + `string_method_of` + `install`。

use rua::core::MemoryLoader;
use rua::{Compiler, Value, Vm};

fn graph_std_unit(src: &str) -> std::sync::Arc<rua::Unit> {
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
    assert!(errors.is_empty(), "the analysis pass should report nothing: {errors:?}");
    let mut cc = Compiler::new(Box::new(loader));
    for h in rua::std::hosts() {
        cc = cc.with_host(h.name, h.params.len());
    }
    cc.compile_graph(&graph)
        .unwrap_or_else(|e| panic!("compilation failed: {}", e.message))
}

fn run(src: &str) -> (Vm, Value) {
    let unit = graph_std_unit(src);
    let mut vm = Vm::new();
    rua::std::install(&mut vm);
    let v = vm.call(&unit, "main::main").expect("the run should not fail");
    (vm, v)
}

fn run_int(src: &str) -> i64 {
    match run(src).1 {
        Value::Int(i) => i,
        other => panic!("expected int, got {other:?}"),
    }
}

fn run_text(vm: &Vm, v: &Value) -> String {
    vm.host_text(v)
        .unwrap_or_else(|| panic!("expected string, got {v:?}"))
        .to_string()
}

/// 期望编译/分析失败，返回拼起来的诊断。
fn err(src: &str) -> String {
    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = rua::ExternalSymbols::default();
    rua::std::declare(&mut ext);
    let graph = rua::load_module_graph_with("main", &loader, &ext);
    let mut msgs: Vec<String> = graph
        .modules
        .iter()
        .flat_map(|m| m.diagnostics.iter().map(|d| d.message.clone()))
        .collect();
    if msgs.is_empty() {
        let mut cc = Compiler::new(Box::new(loader));
        for h in rua::std::hosts() {
            cc = cc.with_host(h.name, h.params.len());
        }
        if let Err(e) = cc.compile_graph(&graph) {
            msgs.push(e.message);
        }
    }
    assert!(!msgs.is_empty(), "expected a diagnostic, but it passed");
    msgs.join("\n")
}

#[test]
fn string_count_counts_occurrences() {
    let n = run_int(
        r#"
use std::string;
fn main() -> int { string::count("a,b,c,a,b", ",") }
"#,
    );
    assert_eq!(n, 4);
}

#[test]
fn string_count_has_a_method_form() {
    let n = run_int(
        r#"
use std::string;
fn main() -> int { "a,b,c".count(",") }
"#,
    );
    assert_eq!(n, 2);
}

/// 空分隔符和 `split("")` 的段数一致（字符数 + 1）：同一个问题两个答案
/// 比没有这个方法更糟。
#[test]
fn string_count_agrees_with_split_on_empty_separator() {
    let n = run_int(
        r#"
use std::string;
fn main() -> int {
    let s = "汉字a";
    let a = string::count(s, "");
    let b = string::split(s, "").len();
    if a == b { a } else { 0 - 1 }
}
"#,
    );
    assert_eq!(n, 3, "3 characters give 3 segments (`split(\"\")` drops the empty ends)");
}

#[test]
fn array_reduce_folds_left() {
    let n = run_int(
        r#"
fn main() -> int {
    let xs = [1, 2, 3, 4];
    xs.reduce(0, |a: int, b: int| a + b)
}
"#,
    );
    assert_eq!(n, 10);
}

/// 空数组返回初值 —— 不需要"没有初值"的那个重载。
#[test]
fn array_reduce_on_empty_is_the_init() {
    let n = run_int(
        r#"
fn main() -> int {
    let xs: array<int> = [];
    xs.reduce(7, |a: int, b: int| a + b)
}
"#,
    );
    assert_eq!(n, 7);
}

/// 累积值不必和元素同类型 —— 这是 `reduce` 和 `map` 最本质的区别。
#[test]
fn array_reduce_can_change_the_accumulator_type() {
    let (vm, v) = run(
        r#"
fn main() -> string {
    let xs = ["a", "b", "c"];
    xs.reduce("", |acc: string, x: string| acc + x)
}
"#,
    );
    assert_eq!(run_text(&vm, &v), "abc");
}

#[test]
fn array_flat_map_flattens_one_level() {
    let n = run_int(
        r#"
use std::string;
fn main() -> int {
    let rows = ["a,b", "c,d"];
    rows.flat_map(|r: string| string::split(r, ",")).len()
}
"#,
    );
    assert_eq!(n, 4);
}

/// 函数返回非数组要当场说清楚，而不是静默当成 `map`。
#[test]
fn array_flat_map_wants_arrays_back() {
    let unit = graph_std_unit(
        r#"
fn main() -> int {
    let xs = [1, 2];
    xs.flat_map(|x: int| x).len()
}
"#,
    );
    let mut vm = Vm::new();
    rua::std::install(&mut vm);
    match vm.call(&unit, "main::main") {
        Ok(v) => panic!("expected a runtime error, got {v:?}"),
        Err(e) => assert!(e.message.contains("returning an array"), "{}", e.message),
    }
}

#[test]
fn dict_entries_pairs_keys_with_values() {
    let n = run_int(
        r#"
fn main() -> int {
    let d = #{ "x": 1, "y": 2 };
    let e = d.entries();
    match e[1][0] {
        "y" => e[1][1] as int,
        _ => 0 - 1,
    }
}
"#,
    );
    assert_eq!(n, 2);
}

/// 成对是运行时保证的：删掉一项之后 `keys` / `values` 的"第 i 项"会错位，
/// `entries` 不会。
#[test]
fn dict_entries_stay_aligned_after_removal() {
    let n = run_int(
        r#"
fn main() -> int {
    let d = #{ "x": 1, "y": 2, "z": 3 };
    d.remove("y");
    let e = d.entries();
    e[1][1] as int
}
"#,
    );
    assert_eq!(n, 3, "after removing the middle entry the second pair is still (z, 3)");
}

#[test]
fn dict_merge_overwrites_and_appends() {
    let n = run_int(
        r#"
fn main() -> int {
    let d = #{ "x": 1 };
    d.merge(#{ "x": 9, "z": 3 });
    d.get("x", 0) * 10 + d.len()
}
"#,
    );
    assert_eq!(n, 92, "x becomes 9 and len becomes 2");
}

/// 键值类型已知时是静态错误：`dict<string, int>` 里合并进字符串值，
/// 不该等到运行期才发现。
#[test]
fn dict_merge_type_mismatch_is_a_static_error() {
    let e = err(
        r#"
fn main() -> int {
    let d: dict<string, int> = #{};
    let o: dict<string, string> = #{};
    d.merge(o);
    0
}
"#,
    );
    assert!(e.contains("merged value") || e.contains("merge"), "{e}");
}

#[test]
fn reduce_wants_a_function() {
    let e = err(
        r#"
fn main() -> int {
    let xs = [1, 2];
    xs.reduce(0, 1)
}
"#,
    );
    assert!(
        e.contains("needs a function") || e.contains("type is unknown"),
        "{e}"
    );
}
