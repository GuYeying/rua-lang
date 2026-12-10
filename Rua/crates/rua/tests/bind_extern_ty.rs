//! 宿主外部类型：脚本侧**不写** `struct` 声明也能构造。
//!
//! 以前 `#[rua::ty] struct P { x: i64 }` 只喂了分析器的"有这个类型、有这些
//! 字段"，编译期的 `ClassDescriptor` 仍然只从脚本源码里造 —— 脚本不写
//! `mod demo { struct P { … } }` 就报「未知类型 `P`」。字段表宿主明明已经给了
//! 一遍，脚本还得抄一遍，两处不同步就是运行期读到错位的字段。
//!
//! 现在 `Compiler::with_externals` 把字段表交给编译器，由它按脚本对象的同一套
//! 规则（每字段 16 字节、偏移按声明顺序）合成 descriptor。值语义不变：
//! `to_value` / `from_value` 还是按字段拷。

#![allow(dead_code)]

use std::sync::Arc;

use rua::core::MemoryLoader;
use rua::{Compiler, ExternalSymbols, Vm};

// ---------------------------------------------------------------------------
// 被导出的 Rust 侧
// ---------------------------------------------------------------------------

#[rua::ty]
struct P {
    x: i64,
    y: i64,
}

#[rua::func(name = "sum")]
fn sum(p: P) -> i64 {
    p.x + p.y
}

/// 宿主用 `P` 当返回值：脚本侧拿到的对象走同一条 descriptor。
#[rua::func(name = "mk")]
fn mk(x: i64, y: i64) -> P {
    P { x, y }
}

fn declare(ext: &mut ExternalSymbols) {
    rua::std::declare(ext);
    __rua_ty_P(ext);
    for (name, params, ret) in [__RUA_DECL_SUM, __RUA_DECL_MK] {
        ext.declare_host_fn_full(name, params, ret);
    }
}

/// 分析 + 编译，`prep` 往同一份 `ext` 上加东西（分析、编译看到的是同一份）。
fn compile(
    src: &str,
    hook_externals: bool,
    prep: impl FnOnce(&mut ExternalSymbols),
) -> Result<Arc<rua::Unit>, String> {
    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = ExternalSymbols::default();
    declare(&mut ext);
    prep(&mut ext);
    let graph = rua::load_module_graph_with("main", &loader, &ext);
    let diags: Vec<String> = graph
        .modules
        .iter()
        .flat_map(|m| m.diagnostics.iter().map(|d| d.message.clone()))
        .collect();
    if !diags.is_empty() {
        return Err(diags.join("；"));
    }
    let mut cc = Compiler::new(Box::new(loader));
    for h in rua::std::hosts() {
        cc = cc.with_host(h.name, h.params.len());
    }
    for (name, params, _) in [__RUA_DECL_SUM, __RUA_DECL_MK] {
        cc = cc.with_host(name, params.len());
    }
    if hook_externals {
        cc = cc.with_externals(&ext);
    }
    cc.compile_graph(&graph)
        .map_err(|e| format!("{}", e.message))
}

/// 编译 + 跑 `main`，返回脚本打出来的值。
fn run(src: &str, prep: impl FnOnce(&mut ExternalSymbols)) -> String {
    let unit = compile(src, true, prep).unwrap_or_else(|e| panic!("should not fail: {e}"));
    let mut vm = Vm::new();
    rua::std::install(&mut vm);
    __rua_install_sum(&mut vm);
    __rua_install_mk(&mut vm);
    vm.attach_unit(Arc::clone(&unit));
    let v = vm.call(&unit, "main::main").expect("the run should not fail");
    vm.display_value(&v)
}

// ---------------------------------------------------------------------------
// 断言
// ---------------------------------------------------------------------------

#[test]
fn script_constructs_extern_ty_without_declaring_it() {
    // 脚本里没有 `struct P` —— 字段名与类型全来自 `#[rua::ty]`。
    let out = run(
        r#"
fn main() -> int {
    let p = P { x: 3, y: 4 };
    sum(p)
}
"#,
        |_| {},
    );
    assert_eq!(out, "7", "the object built by the script was not fed to the host per the field table");
}

#[test]
fn host_returned_extern_ty_is_readable_in_script() {
    // 反方向：宿主造 `P` 返回，脚本读字段。
    let out = run(
        r#"
fn main() -> int {
    let p = mk(10, 20);
    p.x * 100 + p.y
}
"#,
        |_| {},
    );
    assert_eq!(out, "1020");
}

#[test]
fn extern_ty_is_shared_like_a_script_struct() {
    // 脚本内部对象是共享可变（不是深拷贝）。外部类型走同一条 descriptor，
    // 所以行为必须一样 —— 拿脚本自己的 struct 当对照。
    let extern_out = run(
        r#"
fn main() -> int {
    let p = P { x: 1, y: 2 };
    let q = p;
    q.x = 99;
    p.x + sum(q)
}
"#,
        |_| {},
    );
    let script_out = run(
        r#"
struct S { x: int, y: int }
fn sum(s: S) -> int { s.x + s.y }
fn main() -> int {
    let p = S { x: 1, y: 2 };
    let q = p;
    q.x = 99;
    p.x + sum(q)
}
"#,
        |_| {},
    );
    assert_eq!(
        extern_out, script_out,
        "the external type and the script struct disagree on reference behavior"
    );
}

#[test]
fn without_with_externals_it_still_says_unknown_type() {
    // 不接通道时行为不变：报「未知类型」而不是猜一个空布局出来。
    let err = match compile(
        "fn main() -> int { let p = P { x: 1, y: 2 }; sum(p) }",
        false,
        |_| {},
    ) {
        Ok(_) => panic!("without a descriptor it must be rejected at compile time"),
        Err(e) => e,
    };
    assert!(err.contains("unknown type"), "{err}");
    assert!(err.contains('P'), "{err}");
}

#[test]
fn hand_written_declare_struct_needs_no_macro() {
    // 不写宏、手输字段表：`declare_struct` 让分析期认得，`with_externals` 让
    // 编译期造得出 descriptor —— 两边吃同一份 ext。
    let out = run(
        "fn main() -> int { let q = Q { a: 5 }; q.a }",
        |ext| ext.declare_struct("Q", &[("a", "int")]),
    );
    assert_eq!(out, "5");
}

#[test]
fn prefixed_extern_name_matches_module_style() {
    // `#[rua::module]` 导出的类型名带模块前缀，脚本写 `demo::Q { … }`。
    let out = run(
        "fn main() -> int { let q = demo::Q { a: 7 }; q.a }",
        |ext| ext.declare_struct("demo::Q", &[("a", "int")]),
    );
    assert_eq!(out, "7");
}

#[test]
fn script_declaration_wins_over_extern_table() {
    // 两边都有时以脚本为准：脚本三个字段、宿主表两个 —— 能按三个字段构造成立，
    // 说明用的是脚本那份（`add_externals` 见到名字已存在就跳过）。
    let out = run(
        r#"
struct P { x: int, y: int, z: int }
fn main() -> int {
    let p = P { x: 1, y: 2, z: 3 };
    p.z
}
"#,
        |_| {},
    );
    assert_eq!(out, "3");
}

#[test]
fn extern_fields_keep_declaration_order() {
    // 偏移按声明顺序算（x 在 0、y 在 16）。`x`/`y` 两个值故意不对称：
    // 若偏移错位，`p.x` 会读出 7，结果 777 而不是 840。
    let out = run(
        r#"
fn main() -> int {
    let p = P { x: 70, y: 7 };
    sum(p) * 10 + p.x
}
"#,
        |_| {},
    );
    assert_eq!(out, "840");
}

#[test]
fn bad_field_type_string_leaves_no_half_table() {
    // `int<` 解不出类型：`declare_struct` 会静默丢字段。丢掉之后字段表就短了，
    // 造出来的 descriptor 会和宿主结构对不上 —— 这条守住"不能留半截"。
    let mut ext = ExternalSymbols::default();
    ext.declare_struct("Q", &[("a", "int<")]);
    let lost = ext.fields.get("Q").map(|f| f.len()).unwrap_or(0);
    assert_eq!(lost, 0, "an unparseable field string must not leave a half-built field table");
}
