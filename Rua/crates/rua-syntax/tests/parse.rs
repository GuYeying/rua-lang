//! 语法层验收测试：设计文档 §2.3 的完整示例必须原样通过。

use rua_syntax::ast::ExprKind;
use rua_syntax::{parse_expr_source, parse_source, Item, Stmt};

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

fn total_area(shapes: array) -> float {
    let sum = 0.0;
    for s in shapes {
        sum = sum + s.area();
    }
    return sum;
}

fn main() {
    let c = Circle { r: 2.0 };
    let p = Player { name: "Kai", hp: 100 };

    print(c);
    print(total_area([c]));
    print(reflect.name(reflect.type_of(p)));

    for f in reflect.fields(reflect.type_of(p)) {
        print(f.name + " = " + to_string(reflect.get(p, f.name)));
    }
}
"#;

#[test]
fn design_doc_example_parses_clean() {
    let (module, bag) = parse_source(EXAMPLE);
    for d in bag.items() {
        eprintln!("{:?} @{}:{} {}", d.severity, d.span.line, d.span.col, d.message);
    }
    assert!(!bag.has_errors(), "the example should have no syntax error");
    assert_eq!(module.items.len(), 10, "use×2 + trait + struct×2 + impl×3 + fn×2");
}

#[test]
fn items_are_recognized_by_kind() {
    let (module, _) = parse_source(EXAMPLE);
    let mut uses = 0;
    let mut fns = 0;
    let mut structs = 0;
    let mut traits = 0;
    let mut impls = 0;
    for item in &module.items {
        match item {
            Item::Use(_) => uses += 1,
            Item::Fn(_) => fns += 1,
            Item::Struct(_) => structs += 1,
            Item::Trait(_) => traits += 1,
            Item::Impl(_) => impls += 1,
            Item::Enum(_) | Item::TypeAlias(_) | Item::Mod(_) | Item::Const(_) => {}
        }
    }
    assert_eq!((uses, fns, structs, traits, impls), (2, 2, 2, 1, 3));
}

#[test]
fn use_items_are_parsed() {
    let (module, bag) = parse_source(EXAMPLE);
    assert!(!bag.has_errors());
    let Item::Use(u) = &module.items[1] else {
        panic!("the second item should be a use");
    };
    assert_eq!(u.path, vec!["game", "entity"]);
    let items = u.items.as_ref().expect("should be a brace item list");
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].name, "Entity");
    assert_eq!(items[1].name, "Damageable");
}

#[test]
fn use_module_alone_binds_only_the_module_name() {
    let (module, bag) = parse_source("use game::entity;\nfn main() { }\n");
    assert!(!bag.has_errors(), "{:?}", bag.items());
    let Item::Use(u) = &module.items[0] else {
        panic!("the first item should be a use");
    };
    // 语法层不判断最后一段是模块还是项，两条信息都保留，交给名字解析
    assert_eq!(u.path, vec!["game", "entity"]);
    assert!(u.items.is_none());
}

#[test]
fn use_single_item_binds_that_item() {
    let (module, bag) = parse_source("use game::entity::Entity;\n");
    assert!(!bag.has_errors(), "{:?}", bag.items());
    let Item::Use(u) = &module.items[0] else {
        panic!("the first item should be a use");
    };
    assert_eq!(u.path, vec!["game", "entity", "Entity"]);
    assert!(u.items.is_none());
}

#[test]
fn use_rejects_dot_as_separator() {
    let (_, bag) = parse_source("use game.entity;\n");
    assert!(bag.has_errors(), "a dotted path should be rejected");
}

#[test]
fn use_alias_is_recorded() {
    let (module, bag) = parse_source("use game::entity::Entity as E;\n");
    assert!(!bag.has_errors(), "{:?}", bag.items());
    let Item::Use(u) = &module.items[0] else {
        panic!("the first item should be a use");
    };
    assert_eq!(u.alias.as_deref(), Some("E"));
}

#[test]
fn impl_knows_its_trait() {
    let (module, _) = parse_source(EXAMPLE);
    let impls: Vec<_> = module
        .items
        .iter()
        .filter_map(|i| match i {
            Item::Impl(x) => Some(x),
            _ => None,
        })
        .collect();
    assert_eq!(impls[0].trait_name.as_deref(), Some("Shape"));
    assert_eq!(impls[0].target, "Circle");
    assert_eq!(impls[0].fns[0].name, "area");
    assert!(impls[0].fns[0].body.is_some());
}

#[test]
fn interpolation_becomes_pieces() {
    let (module, bag) = parse_source(EXAMPLE);
    assert!(!bag.has_errors(), "{:?}", bag.items());
    let Item::Impl(imp) = &module.items[5] else {
        panic!("item 6 should be impl Display for Circle");
    };
    let body = imp.fns[0].body.as_ref().expect("it has a body");
    let Stmt::Value { expr: ret, .. } = &body.stmts[0] else {
        panic!("should be a return statement");
    };
    let ExprKind::Return(Some(inner)) = &ret.kind else {
        panic!("should be a return");
    };
    let ExprKind::Interp(pieces) = &inner.kind else {
        panic!("the string should carry interpolation, got {:?}", inner.kind);
    };
    assert_eq!(pieces.len(), 3, "`Circle(r=` + expression + `)`");
    match &pieces[1] {
        rua_syntax::StrPiece::Expr(e) => {
            assert!(matches!(e.kind, ExprKind::Field { .. }), "the interpolation should be self.r");
        }
        other => panic!("the second piece should be an expression, got {other:?}"),
    }
}

#[test]
fn precedence_is_standard() {
    // 3.14159265 * self.r * self.r 必须是 ((3.14 * self.r) * self.r)
    let (e, bag) = parse_expr_source("1 + 2 * 3");
    assert!(!bag.has_errors());
    let e = e.expect("it has an expression");
    let ExprKind::Binary { op, rhs, .. } = &e.kind else {
        panic!("the top level should be +");
    };
    assert_eq!(*op, rua_syntax::BinOp::Add);
    assert!(matches!(rhs.kind, ExprKind::Binary { op: rua_syntax::BinOp::Mul, .. }));
}

#[test]
fn if_condition_does_not_swallow_block() {
    let (e, bag) = parse_expr_source("if a { 1 } else { 2 }");
    assert!(!bag.has_errors(), "{:?}", bag.items());
    let e = e.expect("it has an expression");
    assert!(matches!(e.kind, ExprKind::If { .. }));
}

#[test]
fn struct_literal_in_condition_needs_parens() {
    // `if Point { x: 1 } { }` 里第一个 `{` 归块，这是有意的取舍
    let (_, bag) = parse_expr_source("if Point { x: 1 } { 1 }");
    assert!(bag.has_errors(), "an ambiguous form should be reported, not silently interpreted");

    // 加括号就正常
    let (_, bag) = parse_expr_source("if (Point { x: 1 }).x { 1 }");
    assert!(!bag.has_errors(), "{:?}", bag.items());
}

#[test]
fn struct_literal_in_call_args_inside_condition() {
    // 条件里**调用参数**的 `(` 同样解除限制：`if f(Point { x: 1 }) == p {`
    let (_, bag) = parse_expr_source("if f(Point { x: 1 }) == p { 1 }");
    assert!(!bag.has_errors(), "{:?}", bag.items());
}

#[test]
fn closures_and_ranges() {
    let (e, bag) = parse_expr_source("apply(0..10, |x| x * 2)");
    assert!(!bag.has_errors(), "{:?}", bag.items());
    assert!(e.is_some());

    let (e, _) = parse_expr_source("|| 42");
    let e = e.expect("an anonymous function with no parameters");
    assert!(matches!(e.kind, ExprKind::Closure { .. }));
}

#[test]
fn function_type_signature_is_kept() {
    // ADR-020：形状保留在 AST 里，参与检查
    let src = "\
fn apply(cb: function(int, int) -> int) -> int {
    cb(1, 2)
}
";
    let (m, bag) = parse_source(src);
    assert!(!bag.has_errors(), "{:?}", bag.items());

    let Item::Fn(f) = &m.items[0] else {
        panic!("it should be a function");
    };
    let ty = f.params[0].ty.as_ref().expect("the parameter has a type");
    assert_eq!(ty.name, "function");
    assert!(!ty.nullable);
    let sig = ty.fn_sig.as_ref().expect("the shape must be preserved");
    assert_eq!(sig.params.len(), 2);
    assert_eq!(sig.params[0].name, "int");
    assert_eq!(sig.params[1].name, "int");
    assert_eq!(sig.ret.as_ref().map(|r| r.name.as_str()), Some("int"));
    // 外层的返回类型不受影响：内层的 `-> int` 不能贪吃它
    assert_eq!(f.ret.as_ref().map(|r| r.name.as_str()), Some("int"));
}

#[test]
fn function_signature_content_is_parsed() {
    // 形状是契约，不是自由文本：`123`、裸 `->`、`::` 都不是类型引用，必须报。
    // （`intt` / `名字` 会被当成未知类型名 `Named`，静态检查阶段才管。）
    let src = "\
fn map(f: function(intt, 名字, 123, ->, ::) -> 也没有, xs: array) -> array {
    xs
}
";
    let (_, bag) = parse_source(src);
    assert!(bag.has_errors(), "non-type content in the shape should be reported");
}

#[test]
fn function_annotation_does_not_swallow_initializer() {
    // `let g: function(int) -> int = add;` 的 `-> int` 属于注解，`= add` 属于语句
    let (m, bag) = parse_source("fn main() {\n    let g: function(int) -> int = add;\n}\n");
    assert!(!bag.has_errors(), "{:?}", bag.items());
    let Item::Fn(f) = &m.items[0] else {
        panic!("it should be a function");
    };
    let body = f.body.as_ref().unwrap();
    assert_eq!(body.stmts.len(), 1, "the `;` after `= add` must be consumed");
}

#[test]
fn missing_paren_reports_once() {
    // 缺一个 `)` 只报一条：错误恢复不能把函数体交给顶层重解析
    let (_, bag) = parse_source("fn f(cb: function(int) -> int {\n    0\n}\n");
    let errors = bag
        .items()
        .iter()
        .filter(|d| d.severity == rua_syntax::Severity::Error)
        .count();
    assert_eq!(errors, 1, "{:?}", bag.items());
}

#[test]
fn string_annotation_is_opaque() {
    // `f: "任意文字"` 是纯注解：一个 token 都不解析，连括号都不用配平
    let src = "\
fn map(f: \"function(intt, ->, :: ) 没闭合\", xs: array) -> array {
    xs
}
";
    let (m, bag) = parse_source(src);
    assert!(!bag.has_errors(), "{:?}", bag.items());
    let Item::Fn(f) = &m.items[0] else {
        panic!("it should be a function");
    };
    assert_eq!(f.params[0].ty.as_ref().unwrap().name, "", "a bare annotation carries no type name");
    assert_eq!(f.params[1].ty.as_ref().unwrap().name, "array");
}

#[test]
fn function_type_variants_parse() {
    for src in [
        "fn a(f: function) -> int { 0 }",
        "fn b(f: function()) -> int { 0 }",
        "fn c(f: function(int)?) -> int { 0 }",
        "fn d(f: function(function(int) -> int) -> int) -> int { 0 }",
    ] {
        let (_, bag) = parse_source(src);
        assert!(!bag.has_errors(), "{src} → {:?}", bag.items());
    }

    // 括号没闭合要报，不能静默吞掉
    let (_, bag) = parse_source("fn e(f: function(int -> int) -> int { 0 }");
    assert!(bag.has_errors());
}

#[test]
fn reserved_keywords_are_rejected_with_reason() {
    let (_, bag) = parse_source("fn f() { async foo() }");
    assert!(bag.has_errors());

    let (_, bag) = parse_source("macro m() { }");
    assert!(bag.has_errors());
}

#[test]
fn a_declaration_without_a_body_is_an_error() {
    let (_, bag) = parse_source("fn spawn(x: float) -> Entity");
    assert!(bag.has_errors(), "a missing body should be reported");
}

#[test]
fn errors_do_not_stop_the_parser() {
    // 两个独立错误都要报出来
    let (_, bag) = parse_source("fn f() { let = 1 }\nfn g() { let = 2 }");
    assert!(bag.error_count() >= 2, "several errors should be collected: {:?}", bag.items());
}

#[test]
fn use_requires_semicolon() {
    // `use` 是唯一靠分号收尾的顶层项：它没有块边界
    let (_, bag) = parse_source("use std::math\n");
    assert!(bag.has_errors());
    assert!(
        bag.items()
            .iter()
            .any(|d| d.message.contains("a `use` statement must end with `;`")),
        "{:?}",
        bag.items()
    );

    // 缺一个分号只报一次，不该把后面的 item 全带崩
    let (module, bag) = parse_source("use std::math\nfn main() { }\n");
    assert_eq!(bag.items().len(), 1, "{:?}", bag.items());
    assert_eq!(module.items.len(), 2);

    let (_, bag) = parse_source("use std::math;\nfn main() { }\n");
    assert!(!bag.has_errors(), "{:?}", bag.items());
}

#[test]
fn rust_style_tail_expressions_parse() {
    // if/else 链作为函数的返回值，末尾不写 return
    let src = "\
fn classify(n: int) -> string {
    if n == 0 {
        \"zero\"
    } else if n > 0 {
        \"pos\"
    } else {
        \"neg\"
    }
}
";
    let (_, bag) = parse_source(src);
    assert!(!bag.has_errors(), "{:?}", bag.items());

    // match 作为返回值
    let src = "\
fn pick(n: int) -> int {
    match n {
        0 => 1,
        _ => 2,
    }
}
";
    let (_, bag) = parse_source(src);
    assert!(!bag.has_errors(), "{:?}", bag.items());
}

#[test]
fn tail_value_is_killed_by_semicolon() {
    // 尾表达式加分号 → 值被丢弃；语法层不报（语义层才报"缺少返回值"）
    let (_, bag) = parse_source("fn f() -> int {\n    1;\n}\n");
    assert!(!bag.has_errors(), "{:?}", bag.items());
}

#[test]
fn none_is_a_valid_type_name() {
    // `None` 是关键字（值），同时是类型名；`-> None` 必须能解析
    let (m, bag) = parse_source("fn f(a: int) -> None { }\nfn g() -> None? { }\n");
    assert!(!bag.has_errors(), "{:?}", bag.items());
    let rua_syntax::Item::Fn(f) = &m.items[0] else {
        panic!("should be a function");
    };
    assert_eq!(f.ret.as_ref().map(|t| t.name.as_str()), Some("None"));
    assert!(matches!(f.params[0].ty.as_ref().map(|t| &t.name), Some(n) if n == "int"));
}

#[test]
fn lowercase_none_is_just_an_identifier() {
    // 小写 none 现在是普通标识符（关键字已改为大写 None）
    let (m, bag) = parse_source("fn f(none: int) -> int { return none; }\n");
    assert!(!bag.has_errors(), "{:?}", bag.items());
    let rua_syntax::Item::Fn(f) = &m.items[0] else {
        panic!("should be a function");
    };
    assert_eq!(f.params[0].name, "none");
}

#[test]
fn spans_point_at_the_offending_line() {
    let src = "fn f() {\n    let x = \n}\n";
    let (_, bag) = parse_source(src);
    let d = bag.items().first().expect("there is a diagnostic");
    assert_eq!(d.span.line, 3, "the missing expression is on line 3, got {:?}", d);
}

// ---------------------------------------------------------------- 分号规则

#[test]
fn missing_semicolon_is_reported() {
    let (_, bag) = parse_source("fn f() {\n    let x = 1\n    let y = 2;\n}\n");
    assert!(bag.has_errors(), "a let without `;` must be reported");
    assert!(
        bag.items().iter().any(|d| d.message.contains("`;`")),
        "{:?}",
        bag.items()
    );
}

#[test]
fn statement_without_semicolon_merges_into_previous() {
    // 两行 `x = x + 1` 之间没有 `;`：第一行没报错，但两条语句被并成了一条
    // ——规则生效后这种写法必须显式断开
    let (_, bag) = parse_source("fn f() {\n    let x = 0;\n    x = x + 1\n    x = x + 1;\n}\n");
    assert!(bag.has_errors(), "a missing `;` should be reported, not silently joined");

    let (_, bag) = parse_source("fn f() {\n    let x = 0;\n    x = x + 1;\n    x = x + 1;\n}\n");
    assert!(!bag.has_errors(), "{:?}", bag.items());
}

#[test]
fn block_like_statement_needs_no_semicolon() {
    let (_, bag) = parse_source(
        "fn f() {\n    if true { print(1); }\n    let x = 1;\n    while false { }\n}\n",
    );
    assert!(!bag.has_errors(), "a block expression needs no `;`: {:?}", bag.items());
}

#[test]
fn tail_expression_needs_no_semicolon() {
    let (_, bag) = parse_source("fn f() -> int {\n    1\n}\n");
    assert!(!bag.has_errors(), "a trailing block expression may omit `;`: {:?}", bag.items());

    let (_, bag) = parse_source("fn f() -> int {\n    let a = 1;\n    a + 1\n}\n");
    assert!(!bag.has_errors(), "{:?}", bag.items());
}

#[test]
fn line_leading_minus_is_not_a_continuation() {
    // 行首 `-` 不接续上一行：必须报"缺 `;`"，不能静默变成 `a - 1`
    let (_, bag) = parse_source("fn f() -> int {\n    let a = 1;\n    a\n    -1\n}\n");
    assert!(bag.has_errors(), "a leading minus must be reported");
    assert!(
        bag.items().iter().any(|d| d.message.contains("`;`")),
        "{:?}",
        bag.items()
    );

    // 同一行的减法正常
    let (_, bag) = parse_source("fn f() -> int {\n    let a = 1;\n    a - 1\n}\n");
    assert!(!bag.has_errors(), "{:?}", bag.items());

    // 运算符留在行尾时，续行照常工作
    let (_, bag) = parse_source("fn f() -> int {\n    let a = 1;\n    a -\n    1\n}\n");
    assert!(!bag.has_errors(), "{:?}", bag.items());
}

#[test]
fn self_is_an_explicit_parameter() {
    // `self` 就是第一个参数：不写类型，占槽 0。隐式 self 让"方法要不要接收者"看不出来。
    let (module, bag) = parse_source("impl P {\n    fn take(self, dmg: int) {\n    }\n}\n");
    assert!(!bag.has_errors(), "{:?}", bag.items());
    let Item::Impl(i) = &module.items[0] else {
        panic!("should be an impl");
    };
    let params = &i.fns[0].params;
    assert_eq!(params.len(), 2);
    assert_eq!(params[0].name, "self");
    assert!(params[0].ty.is_none(), "self carries no type annotation");
    assert_eq!(params[1].name, "dmg");
}

#[test]
fn associated_fn_has_no_self() {
    // 没有 self 就是关联函数，靠 `Type::name(...)` 调
    let (module, bag) = parse_source("impl P {\n    fn new(n: int) -> P {\n    }\n}\n");
    assert!(!bag.has_errors(), "{:?}", bag.items());
    let Item::Impl(i) = &module.items[0] else {
        panic!("should be an impl");
    };
    assert_eq!(i.fns[0].params.len(), 1);
    assert_ne!(i.fns[0].params[0].name, "self");
}

#[test]
fn qualified_call_parses_as_path() {
    // `Player::new(...)` 是路径调用：与 `math::add(...)` 同一形态
    let (e, bag) = parse_expr_source("Player::new(1)");
    assert!(!bag.has_errors(), "{:?}", bag.items());
    let e = e.expect("there should be an expression");
    let ExprKind::Call { callee, args } = &e.kind else {
        panic!("should be a call, got {:?}", e.kind);
    };
    let ExprKind::Path(p) = &callee.kind else {
        panic!("the callee should be a path");
    };
    assert_eq!(p.segments, vec!["Player", "new"]);
    assert_eq!(args.len(), 1);
}

#[test]
fn field_access_is_not_a_path_separator_error() {
    // `p.name` 的 `.` 是字段访问，不能被"分隔符是 `::`"的检查误伤
    let (e, bag) = parse_expr_source("p.name");
    assert!(!bag.has_errors(), "{:?}", bag.items());
    let e = e.expect("there should be an expression");
    assert!(matches!(e.kind, ExprKind::Field { .. }), "{:?}", e.kind);
}
