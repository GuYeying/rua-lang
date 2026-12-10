//! 模块图验收测试：多文件加载、拓扑序、循环检测、跨模块 trait 解析。

use rua_analysis::{ExternalSymbols, load_module_graph};
use rua_core::MemoryLoader;

fn loader(files: &[(&str, &str)]) -> MemoryLoader {
    MemoryLoader::new(
        files
            .iter()
            .map(|(p, t)| (p.to_string(), t.to_string()))
            .collect::<Vec<_>>(),
    )
}

const ENTITY: &str = r#"
pub struct Entity { id: int }

pub trait Damageable {
    fn take(dmg: int)
}

fn damage(target: Entity, amount: int) -> None {
    target.id = target.id - amount;
}
"#;

const SHAPES: &str = r#"
use game::entity::{ Entity, Damageable };

struct Player { hp: int }

impl Damageable for Player {
    fn take(dmg: int) {
        self.hp = self.hp - dmg;
    }
}

fn main() {
    let p = Player { hp: 100 };
    p.take(5);
}
"#;

#[test]
fn two_modules_load_in_topological_order() {
    let g = load_module_graph(
        "shapes",
        &loader(&[("shapes", SHAPES), ("game.entity", ENTITY)]),
    );

    assert_eq!(g.modules.len(), 2);
    assert!(!g.has_errors(), "{:?}", g.modules[0].diagnostics);
    // 被依赖的 entity 必须排在 shapes 前面
    let names: Vec<&str> = g
        .order
        .iter()
        .map(|&i| g.modules[i].logical.as_str())
        .collect();
    assert_eq!(names, vec!["game.entity", "shapes"]);
}

#[test]
fn cross_module_trait_is_resolved_and_checked() {
    // Damageable 来自另一个模块：现在必须真的查，而不是放行
    let g = load_module_graph(
        "shapes",
        &loader(&[("shapes", SHAPES), ("game.entity", ENTITY)]),
    );
    assert!(!g.has_errors(), "{:?}", g.modules[1].diagnostics);

    let bad = r#"
use game::entity::{ Damageable };

struct Player { hp: int }

impl Damageable for Player {
    fn take() { }
}
"#;
    let g = load_module_graph(
        "shapes",
        &loader(&[("shapes", bad), ("game.entity", ENTITY)]),
    );
    assert!(g.has_errors(), "the arity error must be reported across modules");
    let msgs: Vec<&str> = g
        .modules
        .iter()
        .flat_map(|m| m.diagnostics.iter())
        .map(|d| d.message.as_str())
        .collect();
    assert!(msgs.iter().any(|m| m.contains("wrong parameter count")), "{msgs:?}");
}

#[test]
fn missing_module_is_reported_with_span() {
    let g = load_module_graph("shapes", &loader(&[("shapes", SHAPES)]));
    assert!(g.has_errors());
    let d = g.modules[0]
        .diagnostics
        .iter()
        .find(|d| d.message.contains("was not found"))
        .expect("expected a module-not-found diagnostic");
    assert_eq!(d.span.line, 2, "the span should point at the `use` line");
    assert!(d.message.contains("game.entity"));
}

#[test]
fn declaration_cycle_is_allowed() {
    // 只有声明的环：函数体是惰性的，加载期没有东西要执行，环是安全的
    let a = "use b;\nfn a() { }\n";
    let b = "use a;\nfn b() { }\n";
    let g = load_module_graph("a", &loader(&[("a", a), ("b", b)]));

    assert!(!g.has_errors(), "{:?}", g.modules[0].diagnostics);
    assert_eq!(g.cycles.len(), 1, "the graph should record this cycle");
    let mut names = g.cycles[0].clone();
    names.sort();
    assert_eq!(names, vec!["a", "b"]);
    // 两个模块都要加载到，不能因为环而丢一个
    assert_eq!(g.modules.len(), 2);
    assert_eq!(g.order.len(), 2);
}

#[test]
fn cycle_with_cross_module_trait_and_impl_is_checked() {
    // a 声明 trait，b 实现它，两边互相 use —— 允许，而且要实现得查得出来
    let a = "\
use b;

pub trait Shape {
    fn area() -> float
}

fn helper() -> int { 1 }
";
    let b = "\
use a::Shape;

struct Circle { r: float }

impl Shape for Circle {
    fn area() -> float { 3.0 }
}
";
    let g = load_module_graph("a", &loader(&[("a", a), ("b", b)]));
    assert!(!g.has_errors(), "{:?}", g.modules[0].diagnostics);
    assert_eq!(g.cycles.len(), 1);

    // 方法写错（多一个）时，环里照样能查出来：符号是 SCC 内联合可见的
    let bad = "\
use a::Shape;

struct Circle { r: float }

impl Shape for Circle {
    fn area() -> float { 3.0 }
    fn nope() { }
}
";
    let g = load_module_graph("a", &loader(&[("a", a), ("b", bad)]));
    assert!(g.has_errors(), "a trait check inside a cycle must not be skipped because of the cycle");
}

#[test]
fn three_module_cycle_is_allowed_and_recorded() {
    let a = "use b;\nfn a() { }\n";
    let b = "use c;\nfn b() { }\n";
    let c = "use a;\nfn c() { }\n";
    let g = load_module_graph("a", &loader(&[("a", a), ("b", b), ("c", c)]));

    assert!(!g.has_errors(), "{:?}", g.modules[0].diagnostics);
    assert_eq!(g.cycles.len(), 1);
    assert_eq!(g.cycles[0].len(), 3, "three nodes form one SCC");
}

#[test]
fn self_import_is_recorded_as_a_cycle() {
    let a = "use a;\nfn a() { }\n";
    let g = load_module_graph("a", &loader(&[("a", a)]));
    assert!(!g.has_errors(), "{:?}", g.modules[0].diagnostics);
    assert_eq!(g.cycles.len(), 1);
    assert_eq!(g.cycles[0], vec!["a"]);
}

#[test]
fn acyclic_graph_has_no_cycles() {
    let g = load_module_graph(
        "shapes",
        &loader(&[("shapes", SHAPES), ("game.entity", ENTITY)]),
    );
    assert!(g.cycles.is_empty());
}

#[test]
fn std_namespace_is_not_loaded_from_disk() {
    let src = "use std::reflect;\nuse std::gc;\nfn main() { }\n";
    let g = load_module_graph("main", &loader(&[("main", src)]));
    assert!(!g.has_errors(), "{:?}", g.modules[0].diagnostics);
    assert_eq!(g.modules.len(), 1, "std.* must not trigger loading");
}

#[test]
fn names_from_unused_modules_are_not_visible() {
    // entity 没有 use 进来 → Entity 应当是未定义的名字
    let src = "struct S { e: Entity }\nimpl Damageable for S { fn take(dmg: int) { } }\n";
    let g = load_module_graph("main", &loader(&[("main", src), ("game.entity", ENTITY)]));
    let msgs: Vec<&str> = g
        .modules
        .iter()
        .flat_map(|m| m.diagnostics.iter())
        .map(|d| d.message.as_str())
        .collect();
    assert!(
        msgs.iter().any(|m| m.contains("trait `Damageable` is undefined")),
        "{msgs:?}"
    );
}

#[test]
fn host_declarations_and_source_modules_can_coexist() {
    // 宿主自己声明（`declare_host_fn_full`）与源码模块一起提供声明
    let mut ext = ExternalSymbols::default();
    ext.declare_host_fn_full("host_log", &["string"], None);
    let src = "use std::reflect;\nfn main() { host_log(\"hi\"); }\n";
    let g = load_module_graph("main", &loader(&[("main", src)]));
    assert!(!g.has_errors(), "{:?}", g.modules[0].diagnostics);
    assert!(ext.fns.contains_key("host_log"));
}

// ---------------------------------------------------------------- use 的可见性

const TRAIT_MODULE: &str = "\
pub trait Shape {
    fn area() -> float
}
";

fn diag_text(g: &rua_analysis::ModuleGraph) -> Vec<String> {
    g.modules
        .iter()
        .flat_map(|m| m.diagnostics.iter())
        .map(|d| d.message.clone())
        .collect()
}

#[test]
fn use_module_does_not_leak_its_symbols() {
    // `use a;` 只绑模块名，a 里的 trait 裸名依旧不可见
    let main = "\
use a;

struct S { }

impl Shape for S {
    fn area() -> float { 1.0 }
}
";
    let g = load_module_graph("main", &loader(&[("main", main), ("a", TRAIT_MODULE)]));
    assert!(
        diag_text(&g)
            .iter()
            .any(|m| m.contains("trait `Shape` is undefined")),
        "{:?}",
        diag_text(&g)
    );
}

#[test]
fn use_item_makes_the_name_visible() {
    let main = "\
use a::Shape;

struct S { }

impl Shape for S {
    fn area() -> float { 1.0 }
}
";
    let g = load_module_graph("main", &loader(&[("main", main), ("a", TRAIT_MODULE)]));
    assert!(!g.has_errors(), "{:?}", diag_text(&g));
}

#[test]
fn qualified_name_after_use_module_is_visible() {
    // `use a;` 之后写 `a::Shape`：限定名自带出处，等价于已引入
    let main = "\
use a;

struct S { }

impl a::Shape for S {
    fn area() -> float { 1.0 }
}
";
    let g = load_module_graph("main", &loader(&[("main", main), ("a", TRAIT_MODULE)]));
    assert!(!g.has_errors(), "{:?}", diag_text(&g));
}

#[test]
fn missing_impl_method_is_still_caught_with_qualified_name() {
    // 限定名不能绕过方法检查
    let main = "\
use a;

struct S { }

impl a::Shape for S {
    fn area() -> float { 1.0 }
    fn nope() { }
}
";
    let g = load_module_graph("main", &loader(&[("main", main), ("a", TRAIT_MODULE)]));
    assert!(
        diag_text(&g)
            .iter()
            .any(|m| m.contains("declares no method `nope`")),
        "{:?}",
        diag_text(&g)
    );
}

#[test]
fn use_alias_binds_the_local_name() {
    let main = "\
use a::Shape as Form;

struct S { }

impl Form for S {
    fn area() -> float { 1.0 }
}
";
    let g = load_module_graph("main", &loader(&[("main", main), ("a", TRAIT_MODULE)]));
    assert!(!g.has_errors(), "{:?}", diag_text(&g));
}

// ---------------------------------------------------------------- pub

#[test]
fn private_item_cannot_be_imported() {
    let lib = "struct Secret { id: int }\n";
    let main = "use lib::Secret;\n\nfn main() { }\n";
    let g = load_module_graph("main", &loader(&[("main", main), ("lib", lib)]));
    let msgs = diag_text(&g);
    assert!(
        msgs.iter().any(|m| m.contains("`lib::Secret` is private")),
        "{msgs:?}"
    );
}

#[test]
fn impl_written_in_third_module_still_counts() {
    // impl 表是全程序的：impl 写在 impls 模块里，main 只看得到 lib 也得算数
    let lib = "pub trait Shape { fn area() -> float }\npub struct Circle { r: float }\n";
    let impls =
        "use lib::{Shape, Circle};\n\nimpl Shape for Circle {\n    fn area() -> float { 1.0 }\n}\n";
    let main = "\
use lib::{Shape, Circle};
use impls;

fn show(s: dyn Shape) {
    print(s);
}

fn main() {
    let c = Circle { r: 1.0 };
    show(c);
}
";
    let g = load_module_graph(
        "main",
        &loader(&[("main", main), ("lib", lib), ("impls", impls)]),
    );
    assert!(!g.has_errors(), "{:?}", diag_text(&g));
}

#[test]
fn typo_says_module_has_no_such_name() {
    // 名字压根不存在 vs 存在但私有：两种错因必须说不同的话
    let lib = "pub struct Shared { id: int }\n";
    let main = "use lib::Sharedd;\n\nfn main() { }\n";
    let g = load_module_graph("main", &loader(&[("main", main), ("lib", lib)]));
    let msgs = diag_text(&g);
    assert!(
        msgs.iter()
            .any(|m| m.contains("module `lib` has no `Sharedd`")),
        "{msgs:?}"
    );
    assert!(!msgs.iter().any(|m| m.contains("is private")), "{msgs:?}");
}

#[test]
fn pub_item_can_be_imported() {
    let lib = "pub struct Shared { id: int }\n\npub fn helper() -> int { 1 }\n";
    let main = "use lib::{ Shared, helper };\n\nfn main() { }\n";
    let g = load_module_graph("main", &loader(&[("main", main), ("lib", lib)]));
    assert!(!g.has_errors(), "{:?}", diag_text(&g));
}

#[test]
fn pub_on_impl_is_rejected() {
    let src = "pub impl Shape for Circle { }\n";
    let g = load_module_graph("main", &loader(&[("main", src)]));
    let msgs = diag_text(&g);
    assert!(
        msgs.iter().any(|m| m.contains("`impl` does not take `pub`")),
        "{msgs:?}"
    );
}

#[test]
fn module_scope_still_sees_its_own_private_items() {
    // 私有只限制跨模块：本模块里照样能用
    let src = "\
struct Local { id: int }

fn helper() -> Local { Local { id: 1 } }

fn main() { helper(); }
";
    let g = load_module_graph("main", &loader(&[("main", src)]));
    assert!(!g.has_errors(), "{:?}", diag_text(&g));
}

// ---------------------------------------------------------------- 模块布局

#[test]
fn module_file_and_folder_coexist() {
    // game.rua 是模块本体，game/entity.rua 是子模块 —— 不需要任何 `mod` 声明
    let game = "pub fn start() -> int { 1 }\n";
    let entity = "pub struct Entity { id: int }\n";
    let main = "use game;\nuse game::entity::Entity;\n\nfn main() { }\n";
    let g = load_module_graph(
        "main",
        &loader(&[("main", main), ("game", game), ("game.entity", entity)]),
    );
    assert!(!g.has_errors(), "{:?}", diag_text(&g));
    assert_eq!(g.modules.len(), 3, "both game and game.entity should be loaded");
    assert!(g.cycles.is_empty());
}

#[test]
fn submodule_does_not_require_parent_file() {
    // 没有 game.rua，只有 game/entity.rua 也能用：模块按路径寻址，不靠父模块挂载
    let entity = "pub struct Entity { id: int }\n";
    let main = "use game::entity::Entity;\n\nfn main() { }\n";
    let g = load_module_graph("main", &loader(&[("main", main), ("game.entity", entity)]));
    assert!(!g.has_errors(), "{:?}", diag_text(&g));
}

#[test]
fn mod_rs_layout_gets_a_targeted_hint() {
    // 写了 Rust 风格的 game/mod.rua：报缺失，并告诉他改名
    let src = "use game;\nfn main() { }\n";
    let g = load_module_graph(
        "main",
        &loader(&[("main", src), ("game.mod", "pub fn f() { }\n")]),
    );
    let notes: Vec<&str> = g
        .modules
        .iter()
        .flat_map(|m| m.diagnostics.iter())
        .flat_map(|d| d.notes.iter())
        .map(|s| s.as_str())
        .collect();
    assert!(
        notes.iter().any(|n| n.contains("Rua has no `mod.rs`")),
        "{notes:?}"
    );
}

// ---------------------------------------------------------------- --no-check

const BAD_ANNOTATION: &str = r#"
fn main() {
    let x: int = "not an int";
}
"#;

/// `check = false`：error 级诊断全部丢掉，图照旧建好（模块、顺序、类型表都在）。
#[test]
fn no_check_drops_errors_but_keeps_the_graph() {
    use rua_analysis::{LoadOptions, load_module_graph_opts};

    let files = [("main", BAD_ANNOTATION)];
    let on = load_module_graph("main", &loader(&files));
    assert!(on.has_errors(), "should report by default: {:?}", diag_text(&on));

    let off = load_module_graph_opts(
        "main",
        &loader(&files),
        &ExternalSymbols::default(),
        LoadOptions { check: false },
    );
    assert!(
        !off.has_errors(),
        "with checks off no error should remain: {:?}",
        diag_text(&off)
    );
    // 图本身必须和开着检查时一致：emit 依赖它
    assert_eq!(off.modules.len(), on.modules.len());
    assert_eq!(off.order, on.order);
}

/// 关检查不能连类型推导一起关 —— 类型表是字节码生成的输入，缺了行为就变了。
#[test]
fn no_check_still_fills_the_type_table() {
    use rua_analysis::{LoadOptions, load_module_graph_opts};

    let src = "fn add(a: int, b: float) -> float { a + b }\nfn main() { let x = add(1, 2.5); }\n";
    let g = load_module_graph_opts(
        "main",
        &loader(&[("main", src)]),
        &ExternalSymbols::default(),
        LoadOptions { check: false },
    );
    let main = g.modules.iter().find(|m| m.logical == "main").unwrap();
    assert!(
        !main.types.is_empty(),
        "the type table must not be empty (emit needs it for int-to-float promotion)"
    );
}
/// 语法错误是加载期诊断，`--no-check` 不能把它一起丢掉：
/// 半截 AST 送去 emit 只会得到更难看的失败。
#[test]
fn no_check_keeps_syntax_errors() {
    use rua_analysis::{LoadOptions, load_module_graph_opts};

    let src = "fn main() {\n    let x = ;\n}\n";
    let g = load_module_graph_opts(
        "main",
        &loader(&[("main", src)]),
        &ExternalSymbols::default(),
        LoadOptions { check: false },
    );
    assert!(
        g.has_errors(),
        "syntax errors must remain: {:?}",
        diag_text(&g)
    );
}
/// 回归（别名 × 多模块）：使用点会先 `qualify`（`Id` → `main::Id`），
/// 而别名表按**裸名**登记。少了末段回退，这里会误报"期望 int，实际 Id"——
/// 单文件路径的逻辑名是空串，恰好查得到，所以只测 `analyze_source` 发现不了。
#[test]
fn type_alias_expands_under_a_qualified_module_name() {
    let src = r#"
type Id = int;
type Row = array<int>;

fn show(x: Id) -> Id {
    return x;
}

fn first(r: Row) -> int {
    return r[0];
}

fn main() -> int {
    return show(7);
}
"#;
    let g = load_module_graph("main", &loader(&[("main", src)]));
    assert_eq!(g.modules[0].logical, "main");
    assert!(!g.has_errors(), "{:?}", g.modules[0].diagnostics);
}

/// 末段回退**不能**顺手放行拼错的名字：查不到就是查不到。
#[test]
fn alias_fallback_does_not_swallow_misspelled_types() {
    let src = r#"
type Id = int;

fn show(x: Idd) -> int {
    return 1;
}

fn main() -> int {
    return 0;
}
"#;
    let g = load_module_graph("main", &loader(&[("main", src)]));
    assert!(g.has_errors(), "a misspelled type name must not slip through the alias fallback");
}
