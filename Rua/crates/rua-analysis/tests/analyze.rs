//! 语义分析验收测试。
//!
//! 一组正例（不能有假错误）+ 一组反例（必须报出来且只报该报的）。

use rua_analysis::{analyze_source, builtin_trait};

fn errors(src: &str) -> Vec<String> {
    let p = analyze_source(src);
    p.diagnostics
        .iter()
        .filter(|d| d.severity == rua_syntax::Severity::Error)
        .map(|d| d.message.clone())
        .collect()
}

const EXAMPLE: &str = r#"
use std::reflect;
use game::entity::{ Entity, Damageable };

trait Shape {
    fn area(self) -> float
}

struct Circle {
    r: float
}

impl Shape for Circle {
    fn area(self) -> float {
        return 3.14159265 * self.r * self.r;
    }
}

impl Display for Circle {
    fn fmt(self) -> string {
        return "Circle(r={self.r})";
    }
}

struct Player {
    name: string,
    hp: int,
}

impl Damageable for Player {
    fn take(self, dmg: int) {
        self.hp = self.hp - dmg;
    }
}

fn total_area(shapes: array<dyn Shape>) -> float {
    let sum = 0.0;
    for s in shapes {
        sum = sum + s.area();
    }
    return sum;
}

fn main() {
    let c = Circle { r: 2.0 };
    print(c);
}
"#;

#[test]
fn design_doc_example_has_no_diagnostics() {
    let p = analyze_source(EXAMPLE);
    for d in &p.diagnostics {
        eprintln!("{} @{}:{}", d.message, d.span.line, d.span.col);
    }
    assert!(p.is_clean(), "the example should have no diagnostics: {:?}", errors(EXAMPLE));
}

#[test]
fn symbols_are_collected() {
    let p = analyze_source(EXAMPLE);
    assert!(p.symbols.structs.contains_key("Circle"));
    assert!(p.symbols.structs.contains_key("Player"));
    assert!(p.symbols.traits.contains_key("Shape"));
    assert_eq!(p.symbols.impls.len(), 3);
    assert_eq!(p.symbols.function("main").map(|f| f.params.len()), Some(0));
    assert_eq!(
        p.symbols.function("total_area").map(|f| f.params.len()),
        Some(1)
    );
    // struct 字段顺序必须稳定（JIT 按槽号读写）
    let names: Vec<_> = p.symbols.structs["Player"]
        .fields
        .iter()
        .map(|f| f.name.as_str())
        .collect();
    assert_eq!(names, vec!["name", "hp"]);
}

#[test]
fn duplicate_function_is_reported() {
    let e = errors("fn f() {}\nfn f() {}\n");
    assert_eq!(e.len(), 1, "{e:?}");
    assert!(e[0].contains("defined twice"));
}

#[test]
fn duplicate_field_is_reported() {
    let e = errors("struct S {\n a: int,\n a: int,\n}\n");
    assert_eq!(e.len(), 1, "{e:?}");
    assert!(e[0].contains("redefines field `a`"));
}

#[test]
fn missing_trait_method_is_reported() {
    let e = errors(
        "trait Shape {\n fn area(self) -> float\n fn scale(k: float)\n}\n\
         struct C { r: float }\n\
         impl Shape for C {\n fn area(self) -> float { return 0.0 }\n}\n",
    );
    assert_eq!(e.len(), 1, "{e:?}");
    assert!(e[0].contains("missing method `scale`"), "{e:?}");
}

#[test]
fn extra_method_is_reported() {
    let e = errors(
        "trait Shape {\n fn area(self) -> float\n}\n\
         struct C { r: float }\n\
         impl Shape for C {\n fn area(self) -> float { return 0.0 }\n fn nope() { }\n}\n",
    );
    assert_eq!(e.len(), 1, "{e:?}");
    assert!(e[0].contains("declares no method `nope`"), "{e:?}");
}

#[test]
fn arity_mismatch_is_reported() {
    let e = errors(
        "trait Shape {\n fn scale(k: float)\n}\n\
         struct C { r: float }\n\
         impl Shape for C {\n fn scale() { }\n}\n",
    );
    assert_eq!(e.len(), 1, "{e:?}");
    assert!(e[0].contains("wrong parameter count"), "{e:?}");
}

#[test]
fn duplicate_impl_is_reported() {
    let e = errors(
        "trait T { fn f() }\nstruct S { a: int }\n\
         impl T for S { fn f() {} }\n\
         impl T for S { fn f() {} }\n",
    );
    assert_eq!(e.len(), 1, "{e:?}");
    assert!(e[0].contains("defined twice"), "{e:?}");
}

#[test]
fn unknown_trait_is_reported() {
    let e = errors("struct S { a: int }\nimpl Nope for S { }\n");
    assert_eq!(e.len(), 1, "{e:?}");
    assert!(e[0].contains("trait `Nope` is undefined"), "{e:?}");
}

#[test]
fn unknown_target_type_is_reported() {
    let e = errors("trait T { fn f() }\nimpl T for Missing { fn f() {} }\n");
    assert!(
        e.iter().any(|m| m.contains("target type `Missing` is undefined")),
        "{e:?}"
    );
}

/// 关键的正例：导入的外部 trait 拿不到声明时必须放行，而不是报错。
/// 这条是"类型链断裂即放行"的直接测试 —— 假错误比没有检查更伤。
#[test]
fn imported_trait_is_not_checked() {
    let e = errors(
        "use game::entity::{ Damageable };\n\
         struct Player { hp: int }\n\
         impl Damageable for Player {\n fn whatever_we_like() { }\n}\n",
    );
    assert!(e.is_empty(), "an external trait should pass, but it reported: {e:?}");
}

#[test]
fn builtin_traits_are_known() {
    assert!(builtin_trait("Display").is_some());
    assert!(builtin_trait("Drop").is_some());
    assert!(builtin_trait("Add").is_some());
    assert_eq!(builtin_trait("Add").unwrap().methods[0].arity, 1);
    // 比较类：`==`/`!=` 用 `eq`，`<` `<=` `>` `>=` 用 `cmp`
    assert_eq!(builtin_trait("Eq").unwrap().methods[0].name, "eq");
    assert_eq!(builtin_trait("Ord").unwrap().methods[0].name, "cmp");
    assert_eq!(builtin_trait("Eq").unwrap().methods[0].arity, 1);
    assert!(builtin_trait("Nope").is_none());
}

#[test]
fn display_impl_must_have_fmt() {
    let e = errors("struct C { r: float }\nimpl Display for C { }\n");
    assert_eq!(e.len(), 1, "{e:?}");
    assert!(e[0].contains("missing method `fmt`"), "{e:?}");
}

#[test]
fn duplicate_param_is_reported() {
    let e = errors("fn f(a: int, a: int) {}\n");
    assert_eq!(e.len(), 1, "{e:?}");
    assert!(e[0].contains("duplicate parameter `a`"));
}

// ---------------------------------------------------------------- 隐式返回（Rust 式）

#[test]
fn tail_expression_is_the_return_value() {
    assert!(errors("fn f() -> int {\n    let a = 1;\n    a\n}\n").is_empty());

    // 配合 match：每个分支一个值，末尾没有 `return`
    let src = "\
fn classify(n: int) -> string {
    match n {
        0 => \"zero\",
        _ => \"other\",
    }
}
";
    assert!(errors(src).is_empty(), "{:?}", errors(src));
}

#[test]
fn missing_return_is_reported() {
    let e = errors("fn f() -> int {\n    let a = 1;\n}\n");
    assert_eq!(e.len(), 1, "{e:?}");
    assert!(e[0].contains("missing a return value"), "{e:?}");
}

#[test]
fn empty_body_with_return_type_is_reported() {
    let e = errors("fn f() -> int { }\n");
    assert_eq!(e.len(), 1, "{e:?}");
    assert!(e[0].contains("body is empty"), "{e:?}");
}

#[test]
fn none_return_needs_no_value() {
    // `-> None` 不需要返回值；空体也合法
    assert!(errors("fn f() -> None { }\n").is_empty());
    assert!(errors("fn f() { print(1); }\n").is_empty());
}

#[test]
fn early_return_anywhere_satisfies_the_check() {
    // 保守判定：有 `return` 就放行（是否所有路径覆盖留给运行期 / 类型检查）
    assert!(errors("fn f() -> int {\n    if true { return 1; }\n}\n").is_empty());
}

#[test]
fn impl_method_missing_return_is_reported() {
    let src = "\
trait T { fn f() -> int }
struct S { a: int }
impl T for S {
    fn f() -> int {
        let x = 1;
    }
}
";
    let e = errors(src);
    assert!(e.iter().any(|m| m.contains("missing a return value")), "{e:?}");
}

// ---------------------------------------------------------------- 外部声明

#[test]
fn imported_trait_without_declaration_is_only_a_warning() {
    let src = "use game::entity::{ Damageable };\n\
               struct P { hp: int }\n\
               impl Damageable for P { fn take() { } }\n";
    let p = analyze_source(src);
    assert!(p.is_clean(), "an unloaded module should not report: {:?}", p.diagnostics);
    assert!(
        p.diagnostics
            .iter()
            .any(|d| d.severity == rua_syntax::Severity::Warning),
        "there should be a warning saying the check was skipped: {:?}",
        p.diagnostics
    );
}

#[test]
fn declared_trait_so_methods_get_checked() {
    let mut ext = rua_analysis::ExternalSymbols::default();
    ext.declare_trait("Damageable", &[("take", &["self", "int"], None)]);

    // 参数个数不符 → 报错（接收者一致，只差显式参数）
    let bad = "use game::entity::{ Damageable };\n\
               struct P { hp: int }\n\
               impl Damageable for P { fn take(self) { } }\n";
    let p = rua_analysis::analyze_source_with(bad, &ext);
    assert!(p.has_errors(), "with declarations present it must check: {:?}", p.diagnostics);
    assert!(
        p.diagnostics
            .iter()
            .any(|d| d.message.contains("wrong parameter count"))
    );

    // 实现对了 → 干净
    let good = "use game::entity::{ Damageable };\n\
                struct P { hp: int }\n\
                impl Damageable for P { fn take(self, dmg: int) { } }\n";
    let p = rua_analysis::analyze_source_with(good, &ext);
    assert!(p.is_clean(), "{:?}", p.diagnostics);
}

#[test]
fn complete_externals_turn_missing_trait_into_error() {
    let mut ext = rua_analysis::ExternalSymbols::default();
    ext.declare_trait("Known", &[("f", &[], None)]);
    ext.assume_complete = true;
    let src = "use game::entity::{ Missing };\n\
               struct P { a: int }\n\
               impl Missing for P { }\n";
    let p = rua_analysis::analyze_source_with(src, &ext);
    assert!(p.has_errors(), "with a complete external table, not finding it means it does not exist");
}

#[test]
fn a_declared_struct_counts_as_known_type() {
    let mut ext = rua_analysis::ExternalSymbols::default();
    ext.declare_trait("Spawn", &[("spawn", &[], None)]);
    ext.structs
        .insert("Entity".to_string(), rua_syntax::Span::empty());
    ext.prelude.insert("Entity".to_string());
    let src = "use game::entity::{ Entity, Spawn };\n\
               impl Spawn for Entity { fn spawn() { } }\n";
    let p = rua_analysis::analyze_source_with(src, &ext);
    assert!(p.is_clean(), "{:?}", p.diagnostics);
}

#[test]
fn duplicate_struct_is_reported() {
    let e = errors("struct S { a: int }\nstruct S { b: int }\n");
    assert_eq!(e.len(), 1, "{e:?}");
    assert!(e[0].contains("defined twice"), "{e:?}");
}

#[test]
fn type_namespace_is_shared() {
    // struct / enum / trait / type 四者互斥：跨类别撞名也要报
    for src in [
        "enum E { A }\nstruct E { x: int }\n",
        "trait T { fn f() }\nenum T { A }\n",
        "type A = int;\nstruct A { x: int }\n",
        "struct S { x: int }\ntype S = int;\n",
    ] {
        let e = errors(src);
        assert_eq!(e.len(), 1, "{src}\n{e:?}");
        assert!(e[0].contains("defined twice"), "{src}\n{e:?}");
    }
}

#[test]
fn fn_and_type_names_spaces_are_separate() {
    // `struct Foo` 与 `fn Foo` 共存不冲突：值空间和类型空间是分开的
    let e = errors("struct Foo { x: int }\nfn Foo() -> int {\n    1\n}\n");
    assert!(e.is_empty(), "{e:?}");
}

#[test]
fn duplicate_method_in_one_impl_is_reported() {
    let e = errors(
        "struct V { x: int }\nimpl V {\n fn a(self) -> int { 1 }\n fn a(self) -> int { 2 }\n}\n",
    );
    assert_eq!(e.len(), 1, "{e:?}");
    assert!(e[0].contains("implemented twice"), "{e:?}");
}

#[test]
fn duplicate_trait_impl_reports_once() {
    // 现在在 `collect_impl` 里拦：用末段名比较，报"defined twice"，
    // 第二个 impl 不进表，所以只剩一条。
    let e = errors(
        "trait T {\n fn f(self) -> int\n}\nstruct V { x: int }\n\
         impl T for V {\n fn f(self) -> int { 1 }\n}\n\
         impl T for V {\n fn f(self) -> int { 2 }\n}\n",
    );
    assert_eq!(e.len(), 1, "{e:?}");
    assert!(e[0].contains("defined twice"), "{e:?}");
}

// ------------------------------------------------- 容器的内建方法

#[test]
fn push_checks_element_type() {
    // `array<int>` 里塞 string：以前一声不响，现在按元素类型查
    let e = errors("fn main() {\n    let a: array<int> = [1];\n    a.push(\"x\");\n}\n");
    assert_eq!(e.len(), 1, "{e:?}");
    assert!(e[0].contains("type mismatch"), "{e:?}");
}

#[test]
fn container_method_name_is_checked() {
    let e = errors("fn main() {\n    let a: array<int> = [1];\n    a.foo();\n}\n");
    assert_eq!(e.len(), 1, "{e:?}");
    assert!(e[0].contains("has no method"), "{e:?}");
}

#[test]
fn container_method_arity_is_checked() {
    let e = errors("fn main() {\n    let a: array<int> = [1];\n    a.push();\n}\n");
    assert_eq!(e.len(), 1, "{e:?}");
    assert!(e[0].contains("takes 1 argument(s)"), "{e:?}");
}

#[test]
fn dict_has_checks_key_type() {
    let e =
        errors("fn main() {\n    let d: dict<string, int> = #{ \"k\": 1 };\n    d.has(1);\n}\n");
    assert_eq!(e.len(), 1, "{e:?}");
    assert!(e[0].contains("expected string"), "{e:?}");
}

#[test]
fn for_bind_takes_element_type() {
    // `for v in array<int>` 的 `v` 是 int，赋给 string 变量要报
    let e = errors(
        "fn main() {\n    let a: array<int> = [1];\n    for v in a {\n        let s: string = v;\n    }\n}\n",
    );
    assert_eq!(e.len(), 1, "{e:?}");
    assert!(e[0].contains("expected string"), "{e:?}");
}
