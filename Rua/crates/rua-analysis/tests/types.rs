//! 类型推导的验收测试。
//!
//! 两条主线：**该报的报**、**不该报的不报**。后者同样重要 ——
//! 假错误会训练用户忽略诊断。

use rua_analysis::{Ty, analyze_source};

fn errors(src: &str) -> Vec<String> {
    analyze_source(src)
        .diagnostics
        .iter()
        .filter(|d| d.severity == rua_syntax::Severity::Error)
        .map(|d| d.message.clone())
        .collect()
}

#[test]
fn annotated_function_is_clean() {
    let src = "\
fn add(a: int, b: int) -> int {
    a + b
}

fn main() -> None {
    print(add(1, 2));
}
";
    assert!(errors(src).is_empty(), "{:?}", errors(src));
}

#[test]
fn wrong_return_type_is_reported() {
    let e = errors("fn f() -> int {\n    true\n}\n");
    assert_eq!(e.len(), 1, "{e:?}");
    assert!(e[0].contains("返回值类型不匹配"), "{e:?}");
    assert!(e[0].contains("int"), "{e:?}");
}

#[test]
fn if_requires_bool() {
    // 没有 truthiness：`if 1` 是类型错误
    let e = errors("fn f() {\n    if 1 { print(1); }\n}\n");
    assert_eq!(e.len(), 1, "{e:?}");
    assert!(e[0].contains("必须是 bool"), "{e:?}");
}

#[test]
fn annotated_local_mismatch_is_reported() {
    let e = errors("fn f() {\n    let x: int = \"s\";\n}\n");
    assert_eq!(e.len(), 1, "{e:?}");
    assert!(e[0].contains("局部变量类型不匹配"), "{e:?}");
}

#[test]
fn unannotated_local_takes_initial_type() {
    // 未标注 `let` 按初值定类型：`x` 就是 `string`，`x + 1` 要报。
    // 要传进确定接口而不写注解，唯一出口是 `as`。
    let e = errors("fn f() {\n    let x = \"s\";\n    let y = x + 1;\n}\n");
    assert_eq!(e.len(), 1, "{e:?}");
    assert!(e[0].contains("不能用于"), "{e:?}");
}

#[test]
fn unannotated_local_was_a_hole_before() {
    // 反例的对照：同样两行，把 `as` 写出来就合法。
    assert!(errors("fn f() {\n    let x = \"s\" as any;\n    let y = x + 1;\n}\n").is_empty());
}

#[test]
fn call_argument_mismatch_is_reported() {
    let e = errors("fn take(a: int) {}\nfn main() {\n    take(\"s\");\n}\n");
    assert_eq!(e.len(), 1, "{e:?}");
    assert!(e[0].contains("参数类型不匹配"), "{e:?}");
}

#[test]
fn call_arity_mismatch_is_reported() {
    let e = errors("fn take(a: int, b: int) {}\nfn main() {\n    take(1);\n}\n");
    assert_eq!(e.len(), 1, "{e:?}");
    assert!(e[0].contains("需要 2 个参数"), "{e:?}");
}

#[test]
fn arithmetic_on_bool_is_reported() {
    let e = errors("fn f() -> int {\n    true + 1\n}\n");
    assert!(e.iter().any(|m| m.contains("`+` 不能用于")), "{e:?}");
}

#[test]
fn int_and_float_mix_is_allowed() {
    assert!(errors("fn f() -> float {\n    1 + 2.0\n}\n").is_empty());
}

#[test]
fn return_type_propagates_through_let() {
    // 规则 2：返回类型沿调用链借给未标注变量 —— 记录在标注表里，供 JIT 用
    let p = analyze_source(
        "fn make() -> int {\n    1\n}\nfn main() {\n    let x = make();\n    print(x);\n}\n",
    );
    let f = p.types.function("main").expect("main 有标注");
    let x = f.locals.iter().find(|l| l.name == "x").expect("记着 x");
    assert_eq!(x.ty.ty, Ty::Int);
    assert!(!x.annotated);
}

#[test]
fn match_arms_must_agree() {
    let e = errors(
        "fn f(n: int) -> int {\n    match n {\n        0 => 1,\n        _ => \"s\",\n    }\n}\n",
    );
    assert!(
        e.iter().any(|m| m.contains("`match` 分支类型不一致")),
        "{e:?}"
    );
}

#[test]
fn match_on_enum_and_int_is_clean() {
    let src = "\
enum Suit {
    Hearts,
    Spades,
}

fn f(n: int) -> string {
    match n {
        0 => \"zero\",
        _ => \"other\",
    }
}
";
    assert!(errors(src).is_empty(), "{:?}", errors(src));
}

#[test]
fn non_bool_not_operand_is_reported() {
    let e = errors("fn f() -> bool {\n    !1\n}\n");
    assert!(e.iter().any(|m| m.contains("必须是 bool")), "{e:?}");
}

#[test]
fn dynamic_chain_is_not_guessed() {
    // 导入 / 未知函数 → Dynamic，一律放行（§3.1 第 4 条）
    assert!(
        errors("fn f() {\n    let v = something_unknown();\n    if v { print(v); }\n}\n")
            .is_empty()
    );
}

// ---------------------------------------------------------------- 函数类型注解

#[test]
fn function_signature_is_contract() {
    // ADR-020：`function(int) -> int` 的形状参与检查。
    // 旧语义（§3.7.1 第二档"只给人看"）已经废弃 —— 能标就该查。
    let src = "\
fn wrong_shape(s: string) -> bool {
    true
}

fn apply(cb: function(int) -> int) -> int {
    0
}

fn main() {
    print(apply(wrong_shape));
}
";
    let e = errors(src);
    assert!(
        e.iter().any(|m| m.contains("function")),
        "形状不兼容应当报：{e:?}"
    );
}

#[test]
fn string_annotation_checks_nothing() {
    // `f: "..."` 是纯注解：连"这是函数"都不假设，什么实参都能接
    let src = "\
fn map(f: \"function(int) -> int\", xs: array) -> array {
    xs
}

fn main() {
    print(map(1, [1]));
}
";
    assert!(errors(src).is_empty(), "{:?}", errors(src));
}

#[test]
fn function_param_still_rejects_non_function() {
    // 注解不检查，但 `function` 本身是类型：给函数形参传 int 要报
    let src = "\
fn apply(cb: function(int) -> int) -> int {
    0
}

fn main() {
    print(apply(1));
}
";
    let e = errors(src);
    assert!(e.iter().any(|m| m.contains("期望 function")), "{e:?}");
}

#[test]
fn nullable_annotation_suppresses_check() {
    assert!(errors("fn f(a: int?) -> int? {\n    a\n}\n").is_empty());
}

// ---------------------------------------------------------------- trait 约束

#[test]
fn impl_bound_accepts_type_that_implements() {
    let src = "\
trait Shape {
    fn area() -> float
}

struct Circle { r: float }

impl Shape for Circle {
    fn area() -> float {
        1.0
    }
}

fn show(s: dyn Shape) {
    print(1);
}

fn main() {
    let c = Circle { r: 1.0 };
    show(c);
}
";
    assert!(errors(src).is_empty(), "{:?}", errors(src));
}

#[test]
fn impl_bound_rejects_type_without_impl() {
    let src = "\
trait Shape {
    fn area() -> float
}

struct Circle { r: float }

impl Shape for Circle {
    fn area() -> float {
        1.0
    }
}

struct Square { side: float }

fn show(s: dyn Shape) {
    print(1);
}

fn main() {
    let q = Square { side: 1.0 };
    show(q);
}
";
    let e = errors(src);
    assert!(
        e.iter()
            .any(|m| m.contains("`Square` 没有实现 trait `Shape`")),
        "{e:?}"
    );
}

#[test]
fn impl_bound_is_silent_on_builtin_and_dynamic() {
    // int / 动态值不属于 trait 体系，静态上无从判断 → 一律放行
    let src = "\
trait Shape {
    fn area() -> float
}

fn show(s: dyn Shape) {
    print(1);
}

fn main() {
    show(1);
    show(unknown_value());
}
";
    assert!(errors(src).is_empty(), "{:?}", errors(src));
}

#[test]
fn self_mismatch_gets_its_own_message() {
    // 单独的提示：报"参数个数不符"会把人带偏
    let src = "\
trait Shape {
    fn area(self) -> float
}

struct Circle {
    r: float
}

impl Shape for Circle {
    fn area() -> float {
        3.14
    }
}
";
    let e = errors(src);
    assert!(e.iter().any(|m| m.contains("接收者不一致")), "{:?}", e);
}

#[test]
fn associated_fn_matching_trait_associated_fn_is_clean() {
    // 两边都没有 self → 关联函数，不算错
    let src = "\
trait Factory {
    fn make(n: int) -> int
}

struct S {
    n: int
}

impl Factory for S {
    fn make(n: int) -> int {
        n
    }
}
";
    assert!(errors(src).is_empty(), "{:?}", errors(src));
}
#[test]
fn function_signature_accepts_matching_fn() {
    let src = "\
fn add(a: int, b: int) -> int {
    a + b
}

fn main() {
    let f: function(int, int) -> int = add;
    print(f);
}
";
    assert!(errors(src).is_empty(), "{:?}", errors(src));
}

#[test]
fn function_signature_via_alias() {
    // `type` 别名存在的意义之一就是把长形状收起来（ADR-020）
    let src = "\
type Adder = function(int, int) -> int;

fn add(a: int, b: int) -> int {
    a + b
}

fn main() {
    let f: Adder = add;
    print(f);
}
";
    assert!(errors(src).is_empty(), "{:?}", errors(src));
}

#[test]
fn bare_function_type_skips_shape() {
    // `function` 不写形状 = 只要求"是函数"
    let src = "\
fn add(a: int, b: int) -> int {
    a + b
}

fn main() {
    let f: function = add;
    print(f);
}
";
    assert!(errors(src).is_empty(), "{:?}", errors(src));
}

#[test]
fn named_type_does_not_slip_into_builtin() {
    // `Named` 以前被 `is_dynamic` 算成"未知"，于是 struct 传给 int 一路静默通过。
    let src = "\
struct P { x: int }

fn want(n: int) -> int { n }

fn main() {
    let p = P { x: 1 };
    want(p);
}
";
    let e = errors(src);
    assert_eq!(e.len(), 1, "{e:?}");
    assert!(e.contains(&"参数类型不匹配：期望 int，实际 P".to_string()), "{e:?}");
}

#[test]
fn named_type_does_not_slip_into_container_element() {
    let src = "\
struct P { x: int }

fn main() {
    let xs: array<int> = [P { x: 1 }];
    print(xs);
}
";
    let e = errors(src);
    assert_eq!(e.len(), 1, "{e:?}");
    // 现在逐层查元素，诊断落在元素上而不是整个容器
    assert!(e[0].contains("期望 int，实际 P"), "{e:?}");
}

#[test]
fn named_type_does_not_slip_into_return() {
    let src = "\
struct P { x: int }

fn mk() -> int {
    P { x: 1 }
}
";
    let e = errors(src);
    assert_eq!(e.len(), 1, "{e:?}");
    assert!(e[0].contains("返回值类型不匹配：期望 int，实际 P"), "{e:?}");
}

#[test]
fn none_merges_into_nullable() {
    // `if c { p } else { None }` 合出来是 `Point?`，不是错误。
    // 返回标 `any?`：`any` 是"非空任意值"，装 `None` 会被 ADR-030 拦下。
    let src = "\
struct Point { x: int }

fn maybe(flag: bool) -> any? {
    if flag { Point { x: 1 } } else { None }
}

fn main() {
    let a = maybe(false) as Point?;
    print(a);
}
";
    assert!(errors(src).is_empty(), "{:?}", errors(src));
}

#[test]
fn result_accepts_its_dict_payload() {
    // `Result` 是约定名，值就是 dict（ADR-007）。
    let src = "\
fn parse(n: int) -> Result {
    if n <= 0 { return Err(\"bad\"); }
    return Ok(n);
}
";
    assert!(errors(src).is_empty(), "{:?}", errors(src));
}

#[test]
fn as_to_impossible_builtin_is_reported() {
    // 静态已知是 int，`as string` 恒假，不该留到运行期
    let e = errors("fn main() {\n    let n = 3;\n    let s = n as string;\n    print(s);\n}\n");
    assert_eq!(e.len(), 1, "{e:?}");
    assert!(e[0].contains("`as` 一定失败"), "{e:?}");
}

#[test]
fn as_between_two_structs_is_reported() {
    let src = "\
struct P { x: int }
struct Q { y: int }

fn main() {
    let p = P { x: 1 };
    let q = p as Q;
    print(q);
}
";
    let e = errors(src);
    assert_eq!(e.len(), 1, "{e:?}");
    assert!(e[0].contains("`as` 一定失败"), "{e:?}");
}

#[test]
fn as_from_any_is_fine() {
    let src = "\
fn take(n: int) -> int { n }

fn main() {
    let v: any = 3;
    take(v as int);
}
";
    assert!(errors(src).is_empty(), "{:?}", errors(src));
}

#[test]
fn as_trait_object_narrows_to_struct() {
    // 静态说 `Shape`，值是 `Sq`：`as Sq` 运行期能成立
    let src = "\
trait Shape { fn area(self) -> int }
struct Sq { n: int }
impl Shape for Sq { fn area(self) -> int { self.n * self.n } }

fn draw(s: dyn Shape) -> int {
    let t = s as Sq;
    t.n
}
";
    assert!(errors(src).is_empty(), "{:?}", errors(src));
}

#[test]
fn match_must_be_exhaustive() {
    // 漏一个分支是 bug，不能静默退回 None（否则报错点会飘到几行之外）
    let src = "\
fn sign(n: int) -> string {
    match n {
        1 => \"一\",
        2 => \"二\",
    }
}
";
    let e = errors(src);
    assert_eq!(e.len(), 1, "{e:?}");
    assert!(e[0].contains("`match` 不穷尽"), "{e:?}");
}

#[test]
fn struct_destructure_without_literals_counts_as_exhaustive() {
    let src = "\
struct P { x: int, y: int }

fn main() -> int {
    let p = P { x: 3, y: 4 };
    match p {
        P { x, y } => { x * 10 + y }
    }
}
";
    assert!(errors(src).is_empty(), "{:?}", errors(src));
}

#[test]
fn guarded_branch_alone_is_not_exhaustive() {
    let src = "\
fn f(n: int) -> int {
    match n {
        v if v > 0 => 1,
    }
}
";
    let e = errors(src);
    assert_eq!(e.len(), 1, "{e:?}");
    assert!(e[0].contains("`match` 不穷尽"), "{e:?}");
}

#[test]
fn option_type_is_gone() {
    // `Option` 退役（ADR-025）：可能为空用 `T?`
    let e = errors("fn f() -> Option { return None; }\n");
    assert!(e.iter().any(|m| m.contains("没有 `Option` 类型")), "{e:?}");
}

#[test]
fn nullable_any_is_the_option_replacement() {
    let src = "\
fn inner(n: int) -> any? {
    if n < 0 { return None; }
    return n;
}

fn outer(n: int) -> any? {
    let v = inner(n)?;
    return v + 1;
}
";
    assert!(errors(src).is_empty(), "{:?}", errors(src));
}

#[test]
fn result_takes_no_type_args() {
    // Rua 没有泛型：`Result<int, string>` 以前被静默接受，两个参数一个都没验
    let e = errors("fn f() -> Result<int, string> { return Ok(1); }\n");
    assert!(e.iter().any(|m| m.contains("`Result` 不接受类型参数")), "{e:?}");
}

#[test]
fn named_type_takes_no_type_args() {
    let e = errors("struct P { x: int }\nfn f(p: P<int>) -> int { return p.x; }\n");
    assert!(e.iter().any(|m| m.contains("不接受类型参数")), "{e:?}");
}

#[test]
fn nullable_may_be_compared_with_none() {
    let src = "\
fn maybe(n: int) -> int? {
    if n < 0 { return None; }
    return n;
}

fn main() -> int {
    let v = maybe(1);
    if v == None { return 1; }
    return 0;
}
";
    assert!(errors(src).is_empty(), "{:?}", errors(src));
}

#[test]
fn panic_branch_does_not_pollute_match_type() {
    // `_ => panic(...)` 是 `never`：不参与合流，`match` 的类型由 `int` 分支决定。
    // 没有 `never` 时 panic 返回 `any`，整体合流成 `any`，
    // 返回 `int` 的位置会报"返回值类型未知"（ADR-027）。
    let src = "\
fn f(n: int) -> int {
    match n {
        1 => 2,
        _ => panic(\"只支持 1\")
    }
}
";
    assert!(errors(src).is_empty(), "{:?}", errors(src));
}

#[test]
fn never_branch_lets_other_branch_pick_type() {
    let src = "\
struct P { x: int }

fn f(p: P) -> string {
    match p {
        P { x } => \"有字段\",
        _ => panic(\"不可能\")
    }
}
";
    assert!(errors(src).is_empty(), "{:?}", errors(src));
}

#[test]
fn array_element_must_implement_trait() {
    // `array<dyn Shape>` 以前对元素不做 trait 检查：`compatible` 里
    // `Named` vs `Named` 一律放行（trait 分派要收任何实现者），
    // 所以 `Bad` 能静默混进去。现在逐层递归走 `check_value`。
    let src = "\
trait Shape {
    fn area(self) -> int
}

struct Sq { s: int }
struct Bad { s: int }

impl Shape for Sq {
    fn area(self) -> int { self.s * self.s }
}

fn main() -> int {
    let a: array<dyn Shape> = [Bad { s: 1 }];
    a.len()
}
";
    let e = errors(src);
    assert!(e.iter().any(|m| m.contains("没有实现 trait")), "{e:?}");
}

#[test]
fn array_element_implementing_trait_is_clean() {
    let src = "\
trait Shape {
    fn area(self) -> int
}

struct Sq { s: int }

impl Shape for Sq {
    fn area(self) -> int { self.s * self.s }
}

fn main() -> int {
    let a: array<dyn Shape> = [Sq { s: 1 }];
    a.len()
}
";
    assert!(errors(src).is_empty(), "{:?}", errors(src));
}

#[test]
fn builtin_type_cannot_implement_trait() {
    // `impl X for int` 以前语法通过、编译通过，但 `has` 运行期一定失败。
    let src = "\
trait Showable {
    fn show(self) -> string
}

impl Showable for int {
    fn show(self) -> string { \"int\" }
}
";
    let e = errors(src);
    assert!(e.iter().any(|m| m.contains("不能实现 trait")), "{e:?}");
}

#[test]
fn inherent_and_trait_method_with_same_name_is_reported() {
    // 实测过：`a.area()` 走 trait 版，固有那份永远调不到且无警告。
    let src = "\
trait Shape {
    fn area(self) -> int
}

struct Sq { s: int }

impl Sq {
    fn area(self) -> int { 99 }
}

impl Shape for Sq {
    fn area(self) -> int { 1 }
}
";
    let e = errors(src);
    assert!(e.iter().any(|m| m.contains("同名")), "{e:?}");
}

#[test]
fn bare_trait_name_as_type_is_rejected() {
    // `Shape` 和 `Sq` 在类型位置同形，读者分不出约束和具体类型
    let src = "\
trait Shape {
    fn area(self) -> int
}

struct Sq { s: int }

impl Shape for Sq {
    fn area(self) -> int { 1 }
}

fn f(s: Shape) -> int { 1 }
";
    let e = errors(src);
    assert!(e.iter().any(|m| m.contains("要写 `dyn Shape`")), "{e:?}");
}

#[test]
fn dyn_trait_param_is_clean() {
    let src = "\
trait Shape {
    fn area(self) -> int
}

struct Sq { s: int }

impl Shape for Sq {
    fn area(self) -> int { self.s * self.s }
}

fn f(s: dyn Shape) -> int { s.area() }

fn main() -> int {
    f(Sq { s: 3 })
}
";
    assert!(errors(src).is_empty(), "{:?}", errors(src));
}

#[test]
fn type_pattern_narrows_scrutinee() {
    // `int` 分支里 `v` 就是 int：`let x: int = v` 不该报"类型未知"
    let src = "\
fn f(v: any) -> int {
    match v {
        int => {
            let x: int = v;
            x + 1
        },
        _ => 0
    }
}
";
    assert!(errors(src).is_empty(), "{:?}", errors(src));
}

#[test]
fn type_pattern_needs_wildcard() {
    // 类型空间是开放的（随时能加 struct），类型模式不可能穷尽
    let src = "\
fn f(v: any) -> int {
    match v {
        int => 1,
        string => 2
    }
}
";
    let e = errors(src);
    assert!(e.iter().any(|m| m.contains("不穷尽")), "{e:?}");
}

#[test]
fn trait_pattern_needs_dyn_prefix() {
    let src = "\
trait Shape {
    fn area(self) -> int
}

fn f(v: any) -> int {
    match v {
        Shape => 1,
        _ => 0
    }
}
";
    let e = errors(src);
    assert!(e.iter().any(|m| m.contains("要写 `dyn Shape`")), "{e:?}");
}

#[test]
fn eq_impl_returning_non_bool_is_reported() {
    // `Eq::eq` 的返回类型是契约的一部分：写成 int 会让 `if a == b` 拿 int 当条件
    let src = "\
struct P { n: int }
impl Eq for P {
    fn eq(self, other: P) -> int { 1 }
}
";
    let e = errors(src);
    assert!(e.iter().any(|m| m.contains("返回类型不符")), "{e:?}");
}

#[test]
fn eq_and_ord_impls_are_clean() {
    let src = "\
struct P { n: int }
impl Eq for P {
    fn eq(self, other: P) -> bool { self.n == other.n }
}
impl Ord for P {
    fn cmp(self, other: P) -> int {
        if self.n < other.n { -1 } else { if self.n > other.n { 1 } else { 0 } }
    }
}
";
    assert!(errors(src).is_empty(), "{:?}", errors(src));
}

#[test]
fn for_rejects_non_nullable_next() {
    // `next` 返回不可空的类型，`for` 就永远等不到 None —— 必须编译期拦住
    let src = "\
struct S { n: int }
impl S {
    fn next(self) -> int { 0 }
}
fn main() -> int {
    let s = S { n: 0 };
    for x in s { }
    0
}
";
    let e = errors(src);
    assert!(e.iter().any(|m| m.contains("没法判断何时结束")), "{e:?}");
}

#[test]
fn display_fmt_returning_non_string_is_reported() {
    // `fmt` 的返回值要直接拼进字符串流，写成 int 会到运行期才炸
    let src = "\
struct P { n: int }
impl Display for P {
    fn fmt(self) -> int { 1 }
}
";
    let e = errors(src);
    assert!(e.iter().any(|m| m.contains("返回类型不符")), "{e:?}");
}







// ── `c_function` 注释类型（ADR-069）────────────────────────────────
//
// 这一族守的不是"能不能调"（调用语法和函数值一样），而是**两条边界**：
// 1. C 函数指针不能当成 Rua 函数值用（那边可能把它交给 `thread::spawn`，
//    而 C 指针过不了 `Wire`），反过来也一样；
// 2. `c_int` 这类 C 标量名塌到 Rua 自己的标量上参与检查 —— 宽度由名字表达，
//    别指望语言再开一套隐式转换。

#[test]
fn c_function_annotation_parses_and_displays() {
    // 赋值目标写成 `c_function(...)`：给的却是 `int`，诊断里要能把这名字印出来。
    let e = errors("fn f() {\n    let g: c_function(c_int) -> c_int = 1;\n}\n");
    assert_eq!(e.len(), 1, "{e:?}");
    assert!(e.iter().any(|m| m.contains("c_function(int) -> int")), "{e:?}");
}

#[test]
fn extern_and_rua_function_values_do_not_mix() {
    // 把 C 指针当 Rua 函数值：不放行（`function` 可能被 spawn 到别的 Vm）。
    let e = errors(
        "fn use(f: c_function(c_int) -> c_int) {\n    let g: function = f;\n}\n",
    );
    assert!(!e.is_empty(), "C 指针不该静默变成 function：{e:?}");

    // 反过来也一样：Rua 函数不满足 `c_function` 的形状要求。
    let e = errors(
        "fn cb(x: int) -> int { x }\nfn use(f: c_function(c_int) -> c_int) {\n    let h = f;\n}\nfn main() {\n    use(cb);\n}\n",
    );
    assert!(!e.is_empty(), "Rua 函数不该静默变成 C 指针：{e:?}");
}

#[test]
fn c_scalar_names_are_aliases_not_new_types() {
    // `c_int` 就是 `int`：标了形状的调用点照样按位置检查。
    let clean = errors(
        "fn f(x: c_int) -> c_int { x }\nfn main() -> None {\n    print(f(1));\n}\n",
    );
    assert!(clean.is_empty(), "{clean:?}");

    // 传错了照报（不是"未知类型名一律放行"）。
    let bad = errors("fn f(x: c_int) -> c_int { x }\nfn main() -> None {\n    f(\"a\");\n}\n");
    assert!(!bad.is_empty(), "{bad:?}");
}

#[test]
fn c_function_call_site_checks_arity_and_types() {
    let e = errors(
        "fn use(f: c_function(c_int, c_string) -> c_int) {\n    f(1);\n}\n",
    );
    assert!(!e.is_empty(), "少一个实参应该报：{e:?}");

    let e = errors(
        "fn use(f: c_function(c_int) -> c_int) {\n    let n: string = f(1);\n}\n",
    );
    assert!(!e.is_empty(), "返回类型不是 string：{e:?}");
}
