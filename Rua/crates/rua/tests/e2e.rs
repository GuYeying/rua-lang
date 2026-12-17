//! 端到端：源码 → 分析 → 字节码 → VM。
//!
//! 这一组测试是"整条流水线真的接上了"的唯一证据。单元测试各自绿、
//! 拼起来跑不出结果，是这类项目最常见的失败方式。

use rua::core::MemoryLoader;
use rua::{Compiler, Value, Vm};

fn unit_of(src: &str) -> std::sync::Arc<rua::Unit> {
    let program = rua::analyze_source(src);
    assert!(
        program.is_clean(),
        "the analysis pass should report nothing: {:?}",
        program
            .diagnostics
            .iter()
            .map(|d| d.message.clone())
            .collect::<Vec<_>>()
    );
    Compiler::new(Box::new(MemoryLoader::new(Vec::new())))
        .compile(&program)
        .unwrap_or_else(|e| panic!("compilation failed: {}", e.message))
}

fn run_src(src: &str) -> (Vm, Value) {
    let unit = unit_of(src);
    let mut vm = Vm::new();
    let v = vm.call(&unit, "main").expect("the run should not fail");
    (vm, v)
}

fn run_int(src: &str) -> i64 {
    let (_, v) = run_src(src);
    match v {
        Value::Int(i) => i,
        other => panic!("expected int, got {other:?}"),
    }
}

/// 带标准库跑：单文件入口 `main` + `StdLoader`，走模块图。
///
/// 走 `compile_graph` 而不是 `compile`：`std.result` 是另一个模块，
/// 它的 enum 要进全程序的类型表才构造得出来。
/// 带 std 编译一遍，**不**跑 `main`。要断言运行期错误时用这个再自己 `call`。
fn graph_std_unit(src: &str) -> std::sync::Arc<rua::Unit> {
    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
    let loader = rua::StdLoader::new(Box::new(inner));
    // 标准库两层：签名进外部表（检查），实现挂 VM（运行）。两个都得有，
    // 少一个就是"check 通过、run 报没注册"（ADR-037）。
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

fn run_graph_src(src: &str) -> (Vm, Value) {
    let unit = graph_std_unit(src);
    let mut vm = Vm::new();
    rua::std::install(&mut vm);
    let v = vm.call(&unit, "main::main").expect("the run should not fail");
    (vm, v)
}

fn run_graph_int(src: &str) -> i64 {
    let (_, v) = run_graph_src(src);
    match v {
        Value::Int(i) => i,
        other => panic!("expected int, got {other:?}"),
    }
}

/// 期望编译失败，把诊断拼成一段文本好断言子串。
///
/// 分析阶段的诊断优先：那些是"源码就有错"，不该走到 emit。
fn compile_err(src: &str) -> String {
    let program = rua::analyze_source(src);
    if !program.is_clean() {
        return program
            .diagnostics
            .iter()
            .map(|d| d.message.clone())
            .collect::<Vec<_>>()
            .join("\n");
    }
    match Compiler::new(Box::new(MemoryLoader::new(Vec::new()))).compile(&program) {
        Ok(_) => panic!("expected an error, but it compiled"),
        Err(e) => e.message,
    }
}

#[test]
fn arithmetic_precedence() {
    assert_eq!(run_int("fn main() -> int {\n    1 + 2 * 3\n}\n"), 7);
}

#[test]
fn recursion_works() {
    let src = "\
fn fib(n: int) -> int {
    if n < 2 { n } else { fib(n - 1) + fib(n - 2) }
}
fn main() -> int {
    fib(15)
}
";
    assert_eq!(run_int(src), 610);
}

#[test]
fn if_else_is_an_expression() {
    let src = "\
fn pick(n: int) -> int {
    if n < 0 { -1 } else if n == 0 { 0 } else { 1 }
}
fn main() -> int {
    pick(-5) * 100 + pick(0) * 10 + pick(9)
}
";
    // -1*100 + 0*10 + 1 = -99
    assert_eq!(run_int(src), -99);
}

#[test]
fn match_picks_the_right_arm() {
    let src = "\
fn classify(n: int) -> int {
    match n {
        0 => 10,
        1 => 20,
        _ => 30,
    }
}
fn main() -> int {
    classify(0) + classify(1) + classify(5)
}
";
    assert_eq!(run_int(src), 60);
}

#[test]
fn while_and_break_and_continue() {
    let src = "\
fn main() -> int {
    let i = 0;
    let total = 0;
    while i < 10 {
        i += 1;
        if i == 3 { continue; }
        if i == 6 { break; }
        total += i;
    }
    total
}
";
    // 1+2+4+5 = 12
    assert_eq!(run_int(src), 12);
}

#[test]
fn for_over_array() {
    let src = "\
fn sum(xs: array<int>) -> int {
    let t = 0;
    for x in xs {
        t += x;
    }
    t
}
fn main() -> int {
    sum([1, 2, 3, 4, 5])
}
";
    assert_eq!(run_int(src), 15);
}

#[test]
fn strings_concat_and_interpolate() {
    let src = "\
fn main() -> string {
    let name = \"Rua\";
    \"hello, {name}!\"
}
";
    let (vm, v) = run_src(src);
    assert_eq!(vm.display_value(&v), "hello, Rua!");
}

#[test]
fn short_circuit_does_not_evaluate_rhs() {
    // 右边会除零：短路没生效就会炸
    let src = "\
fn main() -> bool {
    false && (1 / 0 == 1)
}
";
    let (_, v) = run_src(src);
    assert!(matches!(v, Value::Bool(false)));
}

#[test]
fn early_return_exits_the_function() {
    let src = "\
fn f(n: int) -> int {
    if n > 10 { return 100; }
    n
}
fn main() -> int {
    f(50) + f(1)
}
";
    assert_eq!(run_int(src), 101);
}

#[test]
fn divide_by_zero_is_a_runtime_error() {
    let unit = unit_of("fn main() -> int {\n    1 / 0\n}\n");
    let mut vm = Vm::new();
    let e = vm.call(&unit, "main").expect_err("should fail");
    assert_eq!(e.kind, rua::ErrorKind::DivideByZero);
}

#[test]
fn integer_overflow_is_a_runtime_error() {
    // 回绕是 C 的遗传病：`余额 - 价格` 变成天文数字，一路流到别的模块。
    // 夹紧更糟 —— 错误变成一个合法数字。这里选择报错（ADR-032）。
    let unit = unit_of("fn main() -> int {\n    let big = 9223372036854775807;\n    big + 1\n}\n");
    let mut vm = Vm::new();
    let e = vm.call(&unit, "main").expect_err("should fail");
    assert_eq!(e.kind, rua::ErrorKind::Overflow);
    assert!(
        e.message.contains("9223372036854775807 + 1"),
        "{}",
        e.message
    );
}

#[test]
fn integer_overflow_covers_sub_mul_and_neg() {
    // `-i64::MIN` 是唯一一个"取负溢出"：它连结果都表示不出来
    for (src, needle) in [
        (
            "fn main() -> int {\n    let x = -9223372036854775807 - 1;\n    0 - x\n}\n",
            "0 - -9223372036854775808",
        ),
        (
            "fn main() -> int {\n    let x = 3037000500;\n    x * x\n}\n",
            "3037000500 * 3037000500",
        ),
        (
            "fn main() -> int {\n    let x = -9223372036854775807 - 1;\n    -x\n}\n",
            "-( -9223372036854775808 )",
        ),
    ] {
        let unit = unit_of(src);
        let mut vm = Vm::new();
        let e = vm.call(&unit, "main").expect_err("should fail");
        assert_eq!(e.kind, rua::ErrorKind::Overflow, "{src}");
        assert!(
            e.message.contains(needle) || e.message.contains("outside the 64-bit integer range"),
            "{src} → {}",
            e.message
        );
    }
}

#[test]
fn integer_arithmetic_inside_range_still_works() {
    // checked 不能把正常路径弄坏：贴着 i64 边界但不越界
    let src = "\
fn main() -> int {
    let big = 9223372036854775807;
    let neg = -9223372036854775807;
    big + neg + 4611686018427387903 * 2
}
";
    assert_eq!(run_int(src), 9223372036854775806);
}

#[test]
fn dynamic_mismatch_is_a_runtime_error() {
    // 显式 `any` 才走到运行期；`let x = "s"` 推导成 string 只在初值处有效，
    // 重赋值会放宽（ADR-030）。
    let unit = unit_of("fn main() {\n    let x: any = \"s\";\n    print(x + 1);\n}\n");
    let mut vm = Vm::new();
    let e = vm.call(&unit, "main").expect_err("should fail");
    assert_eq!(e.kind, rua::ErrorKind::TypeMismatch);
}

// ----------------------------------- 推导是暂定类型，标注才是契约（ADR-030）

#[test]
fn unannotated_var_accepts_a_different_type() {
    // 脚本式重赋值：推导出 string，赋 int 不断（放宽成 any?）
    let src = "\
fn main() -> int {
    let x = \"s\";
    x = 41;
    x as int
}
";
    assert_eq!(run_int(src), 41);
}

#[test]
fn unannotated_var_accepts_none() {
    let src = "\
fn main() {
    let x = \"s\";
    x = None;
    print(x);
}
";
    let (vm, v) = run_src(src);
    assert_eq!(vm.display_value(&v), "None");
}

#[test]
fn widening_to_nullable_keeps_try_usable() {
    // `string` + `None` → `string?`（不是 `any`），所以 `?` 还能用
    let src = "\
fn main() -> string? {
    let x = \"s\";
    x = None;
    let y = x?;
    return \"ok\";
}
";
    let (vm, v) = run_src(src);
    assert_eq!(vm.display_value(&v), "ok");
}

#[test]
fn widening_drops_further_static_checks() {
    // 放宽成 any? 之后 `x.len()` 不再静态报错，错留到运行期
    let unit = unit_of("fn main() {\n    let x = \"s\";\n    x = 1;\n    print(x.len());\n}\n");
    let mut vm = Vm::new();
    vm.call(&unit, "main").expect_err("should fail at run time");
}

#[test]
fn annotated_var_still_rejects_other_types() {
    let e = compile_err("fn main() {\n    let x: string = \"s\";\n    x = 1;\n}\n");
    assert!(e.contains("assignment type mismatch"), "{e}");
}

#[test]
fn inference_still_reports_at_first_use() {
    // 放宽只发生在"赋值"这一处；初值推出来的类型照样能查
    let e =
        compile_err("fn take(n: int) { }\n\nfn main() {\n    let c = \"s\";\n    take(c);\n}\n");
    assert!(e.contains("argument type mismatch"), "{e}");
}

// --------------------------------- `any` 是非空任意值（ADR-030 第二步）

#[test]
fn any_rejects_none_return() {
    let e = compile_err("fn f() -> any {\n    return None;\n}\n\nfn main() { }\n");
    assert!(e.contains("something possibly None"), "{e}");
}

#[test]
fn any_nullable_accepts_none_return() {
    let (vm, v) =
        run_src("fn f() -> any? {\n    return None;\n}\n\nfn main() {\n    print(f());\n}\n");
    assert_eq!(vm.display_value(&v), "None");
}

#[test]
fn none_into_non_nullable_param_is_rejected() {
    let e = compile_err("fn take(n: int) { }\n\nfn main() {\n    take(None);\n}\n");
    assert!(e.contains("argument type mismatch"), "{e}");
}

#[test]
fn annotated_any_cannot_take_none() {
    // 写 `any` 就是承诺"不会是 None"；要装 None 得写 `any?`
    let e = compile_err("fn main() {\n    let x: any = 1;\n    x = None;\n}\n");
    assert!(e.contains("something possibly None"), "{e}");
}

#[test]
fn unannotated_function_may_use_try() {
    // 未标注 = 最松（Dynamic + nullable），所以 `?` 不该被拦
    let src = "\
fn n() -> int? {
    return None;
}

fn f() {
    let v = n()?;
    print(v);
}

fn main() {
    f();
}
";
    let (vm, v) = run_src(src);
    assert_eq!(vm.display_value(&v), "None");
}

#[test]
fn array_index_out_of_bounds_is_reported() {
    let unit = unit_of("fn main() -> int {\n    let a = [1, 2];\n    a[5]\n}\n");
    let mut vm = Vm::new();
    let e = vm.call(&unit, "main").expect_err("should fail");
    assert_eq!(e.kind, rua::ErrorKind::IndexOutOfBounds);
}

#[test]
fn frame_slots_follow_need_not_a_fixed_cap() {
    // 小函数的小帧：确认"按需分配"没有偷偷给 128 槽
    let unit = unit_of("fn main() -> int {\n    1\n}\n");
    let f = &unit.functions[Vm::find(&unit, "main").unwrap()];
    assert!(f.frame_slots <= 3, "frame_slots = {}", f.frame_slots);
}

#[test]
fn function_value_can_be_called() {
    // 函数是一等公民：`let g = add; g(1, 2)` 走 `CallDyn`，其余与 `Call` 同一条压帧路径
    let src = "\
fn add(a: int, b: int) -> int { a + b }

fn main() -> int {
    let g = add;
    g(20, 22)
}
";
    assert_eq!(run_int(src), 42);
}

#[test]
fn function_value_passes_through_params() {
    let src = "\
fn add(a: int, b: int) -> int { a + b }

fn apply(f: function(int, int) -> int, x: int) -> int { f(x, x) }

fn main() -> int {
    apply(add, 21)
}
";
    assert_eq!(run_int(src), 42);
}

#[test]
fn calling_a_non_function_is_a_runtime_error() {
    let unit = unit_of("fn main() {\n    let x = 1;\n    x(2);\n}\n");
    let mut vm = Vm::new();
    let e = vm.call(&unit, "main").expect_err("should fail");
    assert_eq!(e.kind, rua::ErrorKind::TypeMismatch);
}

#[test]
fn dynamic_call_checks_arity() {
    // 函数值的形状是 `function(int,int)->int`，静态会报；要走运行期这条，
    // 必须显式把它当成 `any`（这是唯一一条绕过静态检查的路）
    let unit = unit_of(
        "fn add(a: int, b: int) -> int { a + b }\n\nfn main() {\n    let g: any = add;\n    g(1);\n}\n",
    );
    let mut vm = Vm::new();
    let e = vm.call(&unit, "main").expect_err("should fail");
    assert_eq!(e.kind, rua::ErrorKind::Arity);
}

#[test]
fn associated_fn_and_explicit_self() {
    // 没有 self 就是关联函数，有 self 就是方法；两者都是普通函数，
    // `Player::take(p, 1)` 与 `p.take(1)` 编出同样的字节码。
    let src = "\
struct P {
    hp: int
}

impl P {
    fn new(hp: int) -> P {
        P { hp: hp }
    }

    fn hurt(self, dmg: int) -> int {
        self.hp = self.hp - dmg;
        self.hp
    }
}

fn main() -> int {
    let p = P::new(100);
    p.hurt(30);
    P::hurt(p, 20)
}
";
    assert_eq!(run_int(src), 50);
}

#[test]
fn method_receiver_and_first_param_are_the_same_slot() {
    // 接收者就是第 0 个参数：这条不成立，`Type::method(obj, ..)` 全盘错位
    let unit = unit_of(
        "struct P { x: int }\n\nimpl P {\n    fn get(self, k: int) -> int { self.x + k }\n}\n\nfn main() -> int {\n    let p = P { x: 1 };\n    p.get(41)\n}\n",
    );
    let f = &unit.functions[Vm::find(&unit, "P::get").unwrap()];
    assert_eq!(f.params, 2, "self + k");
    assert_eq!(
        run_int(
            "struct P { x: int }\n\nimpl P {\n    fn get(self, k: int) -> int { self.x + k }\n}\n\nfn main() -> int {\n    let p = P { x: 1 };\n    P::get(p, 41)\n}\n"
        ),
        42
    );
}

#[test]
fn struct_fields_and_methods_run() {
    // 对象模型最小闭环：字面量 → 字段读 → 字段写 → 方法（静态分派）
    let src = "\
struct Counter {
    n: int
}

impl Counter {
    fn bump(self) {
        self.n = self.n + 1;
    }
}

fn main() -> int {
    let c = Counter { n: 41 };
    c.bump();
    c.n + 1
}
";
    assert_eq!(run_int(src), 43);
}

#[test]
fn method_gets_receiver_as_arg0() {
    // 接收者是隐式 arg0，显式参数排在它后面 —— 这条错了就是整片方法调用全错
    let src = "\
struct P {
    x: int
}

impl P {
    fn plus(self, y: int, z: int) -> int {
        self.x + y + z
    }
}

fn main() -> int {
    let p = P { x: 1 };
    p.plus(20, 300)
}
";
    assert_eq!(run_int(src), 321);
}

#[test]
fn method_on_unknown_receiver_is_dynamic() {
    // 数组元素只剩"是个对象"这一条信息，方法只能运行期按 descriptor 找
    let src = "\
struct A {
    n: int
}

impl A {
    fn twice(self) -> int {
        self.n * 2
    }
}

fn total(xs: array) -> int {
    let s = 0;
    for x in xs {
        s = s + (x.twice() as int);
    }
    s
}

fn main() -> int {
    total([A { n: 10 }, A { n: 11 }])
}
";
    assert_eq!(run_int(src), 42);
    let unit = unit_of(src);
    assert!(
        unit.functions
            .iter()
            .any(|f| rua::disasm::disassemble(f).contains("CallMethodDyn")),
        "should dispatch dynamically"
    );
}

#[test]
fn associated_fn_cannot_be_called_as_a_method() {
    let program = rua::analyze_source(
        "struct P {\n    x: int\n}\n\nimpl P {\n    fn new(x: int) -> P {\n        P { x: x }\n    }\n}\n\nfn main() -> int {\n    let p = P::new(1);\n    p.new(2)\n}\n",
    );
    let e = Compiler::new(Box::new(MemoryLoader::new(Vec::new())))
        .compile(&program)
        .err()
        .expect("calling an associated function as a method should fail at compile time");
    assert!(e.message.contains("is an associated function"), "{}", e.message);
}

#[test]
fn reflect_lists_fields_and_reads_by_name() {
    // 一条函数覆盖所有 struct：字段名从 descriptor 来，值按名字查
    let src = "\
use std::reflect;

struct P {
    name: string,
    hp: int
}

fn main() -> string {
    let p = P { name: \"Kai\", hp: 70 };
    let t = reflect::type_of(p);
    let names = \"\";
    for f in reflect::fields(t) {
        names = names + (f as string) + \",\";
    }
    names + to_string(reflect::get(p, \"hp\")) + \"/\" + reflect::name(t)
}
";
    let (vm, v) = run_src(src);
    let s = vm.display_value(&v);
    assert!(s.starts_with("name,hp,"), "{s}");
    assert!(s.contains(",70/"), "{s}");
    // 单模块编译（`compile`）不知道模块名，类型名就是短名；
    // 图编译（`compile_graph`）是 `模块::类型`（见 `examples/reflect.rua`）
    assert!(s.ends_with("/P"), "{s}");
}

#[test]
fn reflect_get_missing_field_is_none() {
    // 和 `Dict` 缺键一致：读不到不报错
    let src = "\
use std::reflect;

struct P { hp: int }

fn main() -> string {
    let p = P { hp: 1 };
    to_string(reflect::get(p, \"nope\"))
}
";
    let (vm, v) = run_src(src);
    assert_eq!(vm.display_value(&v), "None");
}

#[test]
fn reflect_get_on_non_object_is_an_error() {
    // 但"传进来的不是对象"是类型 bug，必须报出来
    let unit = unit_of("use std::reflect;\n\nfn main() {\n    reflect::get(42, \"x\");\n}\n");
    let mut vm = Vm::new();
    let e = vm.call(&unit, "main").expect_err("should fail");
    assert_eq!(e.kind, rua::ErrorKind::TypeMismatch);
}

#[test]
fn reflect_name_requires_a_type() {
    let unit = unit_of("use std::reflect;\n\nfn main() {\n    reflect::name(\"nope\");\n}\n");
    let mut vm = Vm::new();
    let e = vm.call(&unit, "main").expect_err("should fail");
    assert_eq!(e.kind, rua::ErrorKind::TypeMismatch);
}

#[test]
fn to_string_matches_print() {
    let src = "fn main() -> string {\n    to_string(1.5)\n}\n";
    let (vm, v) = run_src(src);
    assert_eq!(vm.display_value(&v), "1.5");
}

#[test]
fn dict_literal_lookup_and_update() {
    let src = "\
fn main() -> int {
    let d = #{ \"a\": 1, \"b\": 2 };
    d[\"c\"] = 3;
    d[\"a\"] = 10;
    d[\"a\"] + d[\"b\"] + d[\"c\"]
}
";
    assert_eq!(run_int(src), 15);
}

#[test]
fn dict_missing_key_is_none() {
    // 和 §5.4 一致：缺键不报错，返回 None；要区分用 `has`
    let src = "\
fn main() -> string {
    let d = #{ \"a\": 1 };
    let a = to_string(d[\"nope\"]);
    let b = to_string(d.has(\"nope\"));
    let c = to_string(d.has(\"a\"));
    a + \"/\" + b + \"/\" + c
}
";
    let (vm, v) = run_src(src);
    assert_eq!(vm.display_value(&v), "None/false/true");
}

#[test]
fn dict_keeps_insertion_order() {
    let src = "\
fn main() -> string {
    let d = #{};
    d[\"z\"] = 1;
    d[\"a\"] = 2;
    d[\"m\"] = 3;
    to_string(d.keys())
}
";
    let (vm, v) = run_src(src);
    assert_eq!(vm.display_value(&v), r#"["z", "a", "m"]"#);
}

#[test]
fn dict_rejects_float_key() {
    // float 键会让"哈希相等"与"== 相等"不一致（§5.4 排除原因）
    let unit = unit_of("fn main() {\n    let d = #{};\n    d[1.5] = 1;\n}\n");
    let mut vm = Vm::new();
    let e = vm.call(&unit, "main").expect_err("should fail");
    assert_eq!(e.kind, rua::ErrorKind::TypeMismatch);
}

#[test]
fn dict_true_and_one_are_different_keys() {
    let src = "\
fn main() -> int {
    let d = #{ 1: 10, true: 20 };
    d.len()
}
";
    assert_eq!(run_int(src), 2);
}

#[test]
fn array_methods_run() {
    let src = "\
fn main() -> string {
    let xs = [3, 1];
    xs.push(2);
    xs.insert(0, 7);
    let removed = xs.remove(1);
    let popped = xs.pop();
    to_string(xs) + \"/\" + to_string(removed) + \"/\" + to_string(popped) + \"/\" + to_string(xs.len())
}
";
    let (vm, v) = run_src(src);
    // [3,1] → push 2 → [3,1,2] → insert(0,7) → [7,3,1,2]
    // remove(1)=3 → [7,1,2] → pop=2 → [7,1]
    assert_eq!(vm.display_value(&v), "[7, 1]/3/2/2");
}

#[test]
fn array_contains_uses_shallow_equality() {
    let src = "\
fn main() -> bool {
    let xs = [\"a\", 1, true];
    xs.contains(\"a\") && xs.contains(1) && xs.contains(true)
}
";
    let unit = unit_of(src);
    let mut vm = Vm::new();
    let v = vm.call(&unit, "main").unwrap();
    assert_eq!(vm.display_value(&v), "true");
}

#[test]
fn array_method_arity_is_checked() {
    // 契约写在编译器里，静态就拦（以前要跑起来才报 Arity）
    let e = analyze_errors("fn main() {\n    let xs = [];\n    xs.push(1, 2);\n}\n");
    assert!(e.contains("takes 1 argument(s), got 2"), "actual: {e}");
}

#[test]
fn object_model_sees_type_table() {
    // 类型表与函数表是同一份编译产物；对象里存的是 &'static descriptor
    let unit = unit_of("struct S { a: int }\n\nfn main() { let s = S { a: 1 }; }\n");
    // `Result` 是注入的（语言级），所以不能数个数，按名字找
    let s = unit
        .types
        .iter()
        .find(|d| unit.symbol(d.name) == "S")
        .expect("S should have a descriptor");
    assert_eq!(s.fields.len(), 1);
}

#[test]
fn missing_field_is_a_compile_error() {
    let program = rua::analyze_source("struct S { a: int }\n\nfn main() { let s = S { b: 1 }; }\n");
    let e = Compiler::new(Box::new(MemoryLoader::new(Vec::new())))
        .compile(&program)
        .err()
        .expect("a missing field should be reported at compile time");
    assert!(e.message.contains("has no field"), "{}", e.message);
}

#[test]
fn cross_module_call_runs() {
    // 三模块链：main → math → util。跨模块调用在字节码里就是普通 `Call`，
    // 下标指的是整个 Unit 的函数数组，VM 完全不知道模块的存在。
    let loader = MemoryLoader::new(vec![
        (
            "main".to_string(),
            "use math::{ twice };\n\nfn main() -> int {\n    twice(21)\n}\n".to_string(),
        ),
        (
            "math".to_string(),
            "use util::{ bump };\n\npub fn add(a: int, b: int) -> int {\n    a + b\n}\n\npub fn twice(n: int) -> int {\n    add(bump(n), n)\n}\n".to_string(),
        ),
        (
            "util".to_string(),
            "pub fn bump(n: int) -> int {\n    n + 1\n}\n".to_string(),
        ),
    ]);

    let graph = rua::load_module_graph("main", &loader);
    assert!(
        !graph.has_errors(),
        "{:?}",
        graph
            .modules
            .iter()
            .flat_map(|m| &m.diagnostics)
            .map(|d| d.message.clone())
            .collect::<Vec<_>>()
    );

    let unit = Compiler::new(Box::new(MemoryLoader::new(Vec::new())))
        .compile_graph(&graph)
        .unwrap_or_else(|e| panic!("compilation failed: {}", e.message));
    assert_eq!(unit.functions.len(), 4, "three modules, four functions (math has two)");

    let mut vm = Vm::new();
    let v = vm.call(&unit, "main::main").expect("the cross-module call should work");
    match v {
        Value::Int(i) => assert_eq!(i, 43),
        other => panic!("expected int, got {other:?}"),
    }
}

#[test]
fn cross_module_private_fn_is_not_callable() {
    // 私有函数压根不进跨模块可见表：check 拦一次，编译期再拦一次
    let loader = MemoryLoader::new(vec![
        (
            "main".to_string(),
            "use util::{ bump };\n\nfn main() -> int {\n    bump(1)\n}\n".to_string(),
        ),
        (
            "util".to_string(),
            "fn bump(n: int) -> int { n + 1 }\n".to_string(),
        ),
    ]);
    let graph = rua::load_module_graph("main", &loader);
    assert!(graph.has_errors(), "a private function must not be usable via use");
}

#[test]
fn type_meta_is_emitted_for_annotated_params() {
    let unit = unit_of("fn f(a: int, b: float, c: string) -> int {\n    a\n}\n");
    let f = &unit.functions[Vm::find(&unit, "f").unwrap()];
    assert_eq!(f.type_meta.len(), 3, "{:?}", f.type_meta);
    assert_eq!(f.type_meta[0].slot, 0);
    assert!(!f.type_meta[0].nullable);
}

/// 走模块图时单元里的函数名带模块前缀（`main::f`），而类型表按**声明名**（`f`）
/// 索引。两套口径对不上，这张表就恒为空 —— 而 `rua export` / AOT 走的正是
/// 带前缀这条路，所以"编译器知道每个槽是什么类型"曾经只是纸面事实。
#[test]
fn type_meta_survives_module_prefix() {
    let unit = graph_std_unit("fn f(a: int, b: float, c: string) -> int {\n    a\n}\n");
    let f = &unit.functions[Vm::find(&unit, "main::f").unwrap()];
    assert_eq!(f.type_meta.len(), 3, "{:?}", f.type_meta);
    assert_eq!(f.type_meta[0].slot, 0);
    assert_eq!(f.type_meta[0].type_id, 0x103); // `Ty::Int.type_id()`：内建段从 `0x100` 起，int 是第三位
}

/// 具名类型也要进旁表。
///
/// `Ty::is_dynamic()` 把 `Ty::Named` 也算"不确定"，于是 `let p: P = P{..}` 这条
/// 标注以前被整条跳过 —— codegen 永远不知道 `p` 是什么，静态字段偏移无从谈起。
/// 名字能解析到 descriptor 时，旁表里存 descriptor 发的那颗 `type_id`。
#[test]
fn type_meta_keeps_named_types() {
    let src = "\
struct P { x: int, y: int }

fn f(p: P) -> int {
    p.x
}
";
    let unit = graph_std_unit(src);
    let f = &unit.functions[Vm::find(&unit, "main::f").unwrap()];
    assert_eq!(f.type_meta.len(), 1, "{:?}", f.type_meta);
    assert_eq!(f.type_meta[0].slot, 0);
    // 用户类型的 id 由进程级计数器发（ADR-032），不在 `0x100` 段里；
    // 这里只断言"有 id 且不是内建段"，具体数值随进程变。
    assert!(
        f.type_meta[0].type_id >= 0x1000,
        "expected the type_id of the descriptor, got {:#X}",
        f.type_meta[0].type_id
    );
}

// ---------------------------------------------------------------- GC

#[test]
fn gc_reclaims_dead_arrays() {
    let src = "\
fn main() -> int {
    let i = 0;
    let n = 0;
    while i < 20000 {
        let junk = [1, 2, 3];
        n = n + junk.len();
        i = i + 1;
    }
    n
}
";
    let (vm, v) = run_src(src);
    match v {
        Value::Int(i) => assert_eq!(i, 60000),
        other => panic!("expected int, got {other:?}"),
    }
    assert!(vm.gc_runs() > 0, "the collector should have run");
    let (_, arr, _, _) = vm.heap_stats();
    assert!(arr < 5000, "a dead array should be collected, but {} are alive", arr);
}

#[test]
fn gc_keeps_reachable_values() {
    let src = "\
fn main() -> int {
    let keep = [10, 20, 30];
    let i = 0;
    while i < 20000 {
        let junk = [i, i, i];
        i = i + 1;
    }
    keep[0] + keep[2]
}
";
    assert_eq!(run_int(src), 40);
}

#[test]
fn gc_collects_cycles() {
    let src = "\
fn main() -> int {
    let i = 0;
    while i < 20000 {
        let a: array = [1];
        a.push(a);
        i = i + 1;
    }
    i
}
";
    let (vm, v) = run_src(src);
    match v {
        Value::Int(i) => assert_eq!(i, 20000),
        other => panic!("expected int, got {other:?}"),
    }
    let (_, arr, _, _) = vm.heap_stats();
    assert!(arr < 5000, "a self-referential cycle should be collected too, got {}", arr);
}

#[test]
fn gc_keeps_string_literals() {
    // 字面量走 interned 表，它是根 —— 回收之后同一个字面量仍要能加载。
    let src = "\
fn main() -> int {
    let i = 0;
    let n = 0;
    while i < 20000 {
        let s = \"hello\";
        if s == \"hello\" { n = n + 1; }
        i = i + 1;
    }
    n
}
";
    assert_eq!(run_int(src), 20000);
}

#[test]
fn explicit_collect_is_safe() {
    let src = "\
fn main() -> int {
    let a = [1, 2, 3];
    let d = #{ \"k\": a };
    a[0] + d.len()
}
";
    let unit = unit_of(src);
    let mut vm = Vm::new();
    let v = vm.call(&unit, "main").expect("the run should not fail");
    match &v {
        Value::Int(i) => assert_eq!(*i, 2),
        other => panic!("expected int, got {other:?}"),
    }
    vm.collect();
    let v = vm.call(&unit, "main").expect("the run after a collection should not fail");
    match v {
        Value::Int(i) => assert_eq!(i, 2),
        other => panic!("expected int, got {other:?}"),
    }
}

// ------------------------------------------------ `?` 与可空（ADR-007 / ADR-029）
//
// `?` 只管"没有值"：值是 `None` 就提前返回，其余原样透传。
// `Result` 是普通类型，不参与 —— 错误传播走 `match`（见下面 `result_*` 几条）。

#[test]
fn try_operator_unwraps_nullable() {
    let src = "\
fn f(x: int) -> int? {
    if x < 0 { return None; }
    return x * 2;
}
fn g(x: int) -> int? {
    let a = f(x)?;
    return a + 1;
}
fn main() -> int {
    let r = g(3);
    if r == None { 0 } else { r as int }
}
";
    assert_eq!(run_int(src), 7);
}

#[test]
fn try_operator_propagates_none_upward() {
    let src = "\
fn f(x: int) -> int? {
    if x < 0 { return None; }
    return x;
}
fn g(x: int) -> int? {
    let a = f(x)?;
    return a + 100;
}
fn main() -> int {
    if g(-1) == None { 0 } else { 1 }
}
";
    assert_eq!(run_int(src), 0);
}

#[test]
fn try_operator_propagates_through_three_levels() {
    let src = "\
fn lvl1() -> int? { return None; }
fn lvl2() -> int? { let v = lvl1()?; return v; }
fn lvl3() -> int? { let v = lvl2()?; return v; }
fn main() -> int {
    if lvl3() == None { 0 } else { 1 }
}
";
    assert_eq!(run_int(src), 0);
}

/// `?` 对 `Result` 已经没有特权：`Ok(1)?` 就是 `Ok(1)` 本身。
///
/// 这一条锁住语义边界 —— 哪天有人再把 `Result` 塞回 `TryPropagate`，
/// 这里会立刻红。
#[test]
fn try_operator_does_not_unwrap_result() {
    let src = "\
fn f() -> Result { return Ok(41); }
fn g() -> any? {
    let r = f()?;
    if reflect::name(reflect::type_of(r)) == \"Result\" { return 1; }
    return None;
}
fn main() -> int {
    let r = g();
    if r == None { 0 } else { r as int }
}
";
    assert_eq!(run_int(src), 1);
}

/// `?` 用在返回 `Result` 的函数里是编译错误（`-> Result` 不可空）。
#[test]
fn try_operator_rejects_result_return() {
    let e = compile_err(
        "fn f() -> int? { return None; }\n\
         fn g() -> Result { let v = f()?; return Ok(v); }\n\
         fn main() { }\n",
    );
    assert!(e.contains("whose return type is nullable"), "{e}");
}

#[test]
fn result_propagates_with_match() {
    // 没有 `?`，错误传播就是 match + return —— 这行是写法的样板
    let src = "\
fn f(x: int) -> Result {
    if x < 0 { return Err(\"neg\"); }
    return Ok(x);
}
fn g(x: int) -> Result {
    return match f(x) {
        Ok(a) => Ok(a + 100),
        Err(e) => Err(e),
    };
}
fn main() -> int {
    match g(-1) {
        Ok(v) => 1,
        Err(e) => 0,
    }
}
";
    assert_eq!(run_int(src), 0);
}

#[test]
fn result_chain_keeps_the_first_error() {
    let src = "\
fn lvl1() -> Result { return Err(\"deep\"); }
fn lvl2() -> Result { return match lvl1() { Ok(v) => Ok(v), Err(e) => Err(e) }; }
fn lvl3() -> Result { return match lvl2() { Ok(v) => Ok(v), Err(e) => Err(e) }; }
fn main() -> int {
    match lvl3() {
        Ok(v) => 1,
        Err(e) => 0,
    }
}
";
    assert_eq!(run_int(src), 0);
}

#[test]
fn try_operator_propagates_none() {
    // `Option` 已退役（ADR-025）：可能为空就写 `any?`
    let src = "\
fn f() -> any? { return None; }
fn g() -> any? { let v = f()?; return v; }
fn main() -> int {
    let r = g();
    if r == None { 1 } else { 0 }
}
";
    assert_eq!(run_int(src), 1);
}

#[test]
fn ok_and_err_carry_payload() {
    // `Ok` / `Err` 是 `Result` 的变体（ADR-028 5b），载荷靠 `match` 取，
    // 不再是 `#{ ok, value }` 的字典下标。
    let src = "\
fn main() -> int {
    let a = Ok(41);
    let b = Err(\"boom\");
    match a {
        Ok(v) => v as int + 1,
        Err(e) => 0,
    }
}
";
    assert_eq!(run_int(src), 42);
}

// ---------------------------------------------------------------- 匿名函数（ADR-008，无捕获）

#[test]
fn lambda_is_callable() {
    let src = "\
fn main() -> int {
    let double = |x: int| x * 2;
    double(21)
}
";
    assert_eq!(run_int(src), 42);
}

#[test]
fn lambda_can_be_passed_as_argument() {
    let src = "\
fn apply(f: function(int) -> int, x: int) -> int {
    return f(x);
}
fn main() -> int {
    let add7 = |x| x + 7;
    apply(add7, 35)
}
";
    assert_eq!(run_int(src), 42);
}

#[test]
fn zero_arg_lambda() {
    let src = "\
fn main() -> int {
    let f = || 42;
    f()
}
";
    assert_eq!(run_int(src), 42);
}

#[test]
fn lambda_can_annotate_its_return_type() {
    // `-> T` 的用处：函数体推不出来的场合由标注钉死（典型是链式组合子）
    let src = "\
fn main() -> int {
    let xs = [1, 2, 3];
    let ys = xs.map(|x: int| -> int { x * 2 });
    ys[0] + 1
}
";
    assert_eq!(run_int(src), 3);
}

#[test]
fn lambda_return_annotation_is_checked() {
    let e = analyze_errors("fn main() -> int { let f = |x: int| -> string { x * 2 }; 0 }");
    assert!(e.contains("annotated to return `string`"), "{e}");
    assert!(e.contains("inferred as `int`"), "{e}");
}

#[test]
fn lambda_body_return_and_return_type_inference() {
    // 闭包里的 `return` 按闭包自身返回类型检查，并且参与未标注闭包的返回类型推导。
    let src = "\
fn outer() -> string {
    let f = |x: int| -> int {
        if x > 0 { return x * 2; }
        return 0;
    };
    let g = |x: int| {
        if x > 0 { return 1; }
        return 0;
    };
    let _ = f(1) + g(1);
    return \"ok\";
}
fn main() -> int {
    let f = |x: int| -> int {
        if x > 0 { return 1; }
        return 0;
    };
    return f(2) + f(-1);
}
";
    assert!(analyze_errors(src).is_empty(), "{}", analyze_errors(src));
    assert_eq!(run_int(src), 1);
}

#[test]
fn lambda_bare_return_with_void_or_none_annotation() {
    let src = "\
fn main() -> int {
    let a = |x: int| -> void {
        if x > 0 { return; }
        print(x);
    };
    let b = |x: int| -> None {
        if x > 0 { return; }
        print(x);
    };
    a(1);
    b(1);
    return 0;
}
";
    assert!(analyze_errors(src).is_empty(), "{}", analyze_errors(src));
    assert_eq!(run_int(src), 0);
}

#[test]
fn lambda_void_annotation_rejects_value_return() {
    let e = analyze_errors(
        "fn main() -> int { let f = |x: int| -> void { if x > 0 { return 1; } }; f(0); 0 }",
    );
    assert!(e.contains("expected None, found int"), "{e}");
}

// ---------------------------------------------------------------- 可调用对象（ADR-008 替代捕获）

#[test]
fn object_with_call_method_is_callable() {
    let src = "\
trait Fn1 { fn call(self, x: int) -> int }
struct Adder { n: int }
impl Fn1 for Adder { fn call(self, x: int) -> int { return self.n + x; } }
fn main() -> int {
    let a = Adder { n: 10 };
    a(32)
}
";
    assert_eq!(run_int(src), 42);
}

// ---------------------------------------------------------------- 字符串插值 / Display（ADR-009）

/// 回归：`ConcatN` 曾经读段槽时不加 `frame_base`，顶层帧（base=0）掩盖了它，
/// 所有函数内部的插值都读到别人的槽。
#[test]
fn interpolation_inside_function_frame() {
    let src = "\
fn wrap(a: int) -> string {
    return \"[{a}]\";
}
fn main() -> string {
    return wrap(7);
}
";
    let (vm, v) = run_src(src);
    assert_eq!(vm.display_value(&v), "[7]");
}

#[test]
fn fmt_is_an_ordinary_method() {
    let src = "\
struct Point { x: int, y: int }
impl Point {
    fn fmt(self) -> string { return \"({self.x}, {self.y})\"; }
}
fn main() -> string {
    let p = Point { x: 1, y: 2 };
    return p.fmt();
}
";
    let (vm, v) = run_src(src);
    assert_eq!(vm.display_value(&v), "(1, 2)");
}

/// `print(p)` 会先调 `p.fmt()`，中间要占用调用窗口的 `dst+1`。
/// 这条测的是特化没有踩坏调用者后面的变量。
#[test]
fn print_specialization_does_not_clobber_slots() {
    let src = "\
struct P { x: int }
impl P {
    fn fmt(self) -> string { return \"P\"; }
}
fn main() -> int {
    let p = P { x: 1 };
    print(p);
    print(p.fmt());
    print(p);
    return p.x + 41;
}
";
    assert_eq!(run_int(src), 42);
}

#[test]
fn callable_object_passes_as_param() {
    let src = "\
trait Fn1 { fn call(self, x: int) -> int }
struct Scale { k: int }
impl Fn1 for Scale { fn call(self, x: int) -> int { return self.k * x; } }
fn apply(f: dyn Fn1, x: int) -> int { return f(x); }
fn main() -> int {
    let s = Scale { k: 6 };
    apply(s, 7)
}
";
    assert_eq!(run_int(src), 42);
}

// ---------------------------------------------------------------- 模式匹配（ADR-010）

#[test]
fn match_destructures_struct_fields() {
    let src = "\
struct P { x: int, y: int }
fn main() -> int {
    let p = P { x: 3, y: 4 };
    match p {
        P { x, y } => { return x * 10 + y; }
    }
}
";
    assert_eq!(run_int(src), 34);
}

#[test]
fn match_type_pattern_dispatches() {
    // `int` 分支里 `v` 收窄成 int，`v + 1` 走整数加法（ADR-027）
    let src = "\
struct Sq { s: int }
fn pick(v: any) -> int {
    match v {
        int => v + 1,
        Sq => 7,
        _ => 0
    }
}
fn main() -> int { pick(41) }
";
    assert_eq!(run_int(src), 42);
}

#[test]
fn match_dyn_pattern_uses_implements() {
    let src = "\
trait Shape { fn area(self) -> int }
struct Sq { s: int }
impl Shape for Sq { fn area(self) -> int { self.s * self.s } }
fn area_of(v: any) -> int {
    match v {
        dyn Shape => v.area(),
        _ => 0
    }
}
fn main() -> int { area_of(Sq { s: 6 }) }
";
    assert_eq!(run_int(src), 36);
}

#[test]
fn comparison_operators_use_eq_and_ord() {
    // `==`/`!=` 走 `Eq::eq`，`<` `<=` `>` `>=` 走 `Ord::cmp`（-1/0/1）。
    // 每条命中的放进 r 的不同二进制位，一次跑完 7 个判断。
    let src = "\
struct V { x: int }

impl Eq for V {
    fn eq(self, other: V) -> bool { self.x == other.x }
}

impl Ord for V {
    fn cmp(self, other: V) -> int {
        if self.x < other.x { -1 } else { if self.x > other.x { 1 } else { 0 } }
    }
}

fn main() -> int {
    let a = V { x: 1 };
    let b = V { x: 2 };
    let c = V { x: 1 };
    let r = 0;
    if a == c { r = r + 1 }
    if a != b { r = r + 2 }
    if a < b { r = r + 4 }
    if a <= c { r = r + 8 }
    if b > a { r = r + 16 }
    if b >= a { r = r + 32 }
    if a == b { r = r + 64 }
    r
}
";
    assert_eq!(run_int(src), 63);
}

#[test]
fn for_uses_next_when_type_has_it() {
    // 迭代器协议（ADR-027）：`fn next(self) -> T?`，`None` 就停。
    // 循环变量是 `T` 而不是 `any` —— `let y: int = x` 能过就是证据。
    let src = "\
struct Countdown { n: int }

impl Countdown {
    fn next(self) -> int? {
        if self.n <= 0 { return None; }
        let v = self.n;
        self.n = self.n - 1;
        v
    }
}

fn main() -> int {
    let c = Countdown { n: 3 };
    let sum = 0;
    for x in c {
        let y: int = x;
        sum = sum + y;
    }
    sum
}
";
    assert_eq!(run_int(src), 6);
}

#[test]
fn for_over_an_any_iterator_still_uses_next() {
    // 静态看不见类型（`any` 返回值）时不能直接当数组 —— 以前会在运行期
    // 报"`len` 需要 array"，明明这个值有 `next`（ADR-036）。
    let src = "\
struct Countdown { n: int }

impl Countdown {
    fn next(self) -> int? {
        if self.n <= 0 { return None; }
        let v = self.n;
        self.n = self.n - 1;
        v
    }
}

fn mk() -> any { Countdown { n: 3 } }

fn main() -> int {
    let sum = 0;
    // 迭代器类型本身是 `any`，所以元素也只能是 `any`：进 `int` 要断言
    for x in mk() {
        sum = sum + (x as int);
    }
    sum
}
";
    assert_eq!(run_int(src), 6);
}

#[test]
fn for_over_an_any_array_still_indexes() {
    // 动态 for 的数组分支：`IsType` 判中是数组就走下标循环
    let src = "\
fn mk() -> any { [10, 20, 12] }

fn main() -> int {
    let sum = 0;
    for x in mk() {
        sum = sum + (x as int);
    }
    sum
}
";
    assert_eq!(run_int(src), 42);
}

#[test]
fn for_over_a_struct_without_next_is_a_compile_error() {
    let src = "\
struct P { v: int }
fn main() -> int {
    let p = P { v: 1 };
    for x in p { print(x); }
    0
}
";
    let err = compile_err(src);
    assert!(err.contains("has no `next` method"), "actual: {err}");
    assert!(
        err.contains("fn next(self) -> T?"),
        "the error should suggest a fix: {err}"
    );
}

#[test]
fn for_over_a_non_iterable_runtime_value_names_the_type() {
    // 动态分支走到最后不是数组、没有 `next`：错误里要带实际类型，
    // 否则用户不知道自己在 for 一个 int。
    let src = "\
fn mk() -> any { 3 }
fn main() -> int {
    for x in mk() { print(x); }
    0
}
";
    let unit = unit_of(src);
    let mut vm = Vm::new();
    let err = vm.call(&unit, "main").expect_err("should fail at run time");
    // `int` 上没有被注册过的 `next`（ADR-043 之后数字也走注册表分派）：
    // 报错要带实际类型，用户才知道自己在 for 一个 int。
    assert!(
        err.message.contains("`int`") && err.message.contains("next"),
        "actual: {}",
        err.message
    );
}

#[test]
fn display_fmt_is_used_by_print_to_string_and_interp() {
    // 三条路必须同一份文本：`print` / `to_string` / 插值。
    // 以前只有 `print` 特化，另外两条会打出 `<P#0>`（ADR-027 第 7 步之三）。
    let src = "\
struct P { x: int }

impl Display for P {
    fn fmt(self) -> string { \"P!\" }
}

fn main() -> int {
    let p = P { x: 1 };
    let a = to_string(p);
    let b = \"v={p}\";
    if a == \"P!\" && b == \"v=P!\" { 1 } else { 0 }
}
";
    assert_eq!(run_int(src), 1);
}

#[test]
fn match_destructure_with_literal_field_and_rest() {
    let src = "\
struct P { x: int, y: int }
fn pick(p: P) -> int {
    match p {
        P { x: 0, .. } => 100,
        P { x: 1, y: 9 } => 200,
        P { .. } => 300,
    }
}
fn main() -> int {
    let a = pick(P { x: 0, y: 7 });
    let b = pick(P { x: 1, y: 9 });
    let c = pick(P { x: 5, y: 5 });
    a + b + c
}
";
    assert_eq!(run_int(src), 600);
}

#[test]
fn match_nested_destructure() {
    let src = "\
struct In { v: int }
struct Out { inner: In, tag: int }
fn main() -> int {
    let o = Out { inner: In { v: 7 }, tag: 1 };
    match o {
        Out { inner: In { v }, .. } => v,
        _ => 0,
    }
}
";
    assert_eq!(run_int(src), 7);
}

#[test]
fn match_or_pattern() {
    let src = "\
fn kind(n: int) -> int {
    match n {
        1 | 2 | 3 => 1,
        4 | 5 => 2,
        _ => 3,
    }
}
fn main() -> int {
    kind(2) * 100 + kind(4) * 10 + kind(9)
}
";
    assert_eq!(run_int(src), 123);
}

#[test]
fn match_guard() {
    let src = "\
fn grade(n: int) -> int {
    match n {
        v if v > 90 => 3,
        v if v > 60 => 2,
        _ => 1,
    }
}
fn main() -> int {
    grade(95) * 100 + grade(70) * 10 + grade(10)
}
";
    assert_eq!(run_int(src), 321);
}

#[test]
fn match_guard_on_destructured_field() {
    let src = "\
struct P { x: int, y: int }
fn main() -> int {
    let p = P { x: 9, y: 1 };
    match p {
        P { x, .. } if x > 5 => x,
        _ => 0,
    }
}
";
    assert_eq!(run_int(src), 9);
}

fn compile_message(src: &str) -> String {
    let program = rua::analyze_source(src);
    match Compiler::new(Box::new(MemoryLoader::new(Vec::new()))).compile(&program) {
        Ok(_) => panic!("this one should fail to compile"),
        Err(e) => e.message,
    }
}

/// 只收**分析阶段**的错误（parser + 语义）。语法错误到不了 `Compiler::compile`。
fn analyze_errors(src: &str) -> String {
    let program = rua::analyze_source(src);
    program
        .diagnostics
        .iter()
        .filter(|d| d.severity == rua::Severity::Error)
        .map(|d| d.message.clone())
        .collect::<Vec<_>>()
        .join(" | ")
}

#[test]
fn or_pattern_rejects_binding() {
    let src = "\
fn main() -> int {
    let n = 1;
    match n { a | 2 => 0, _ => 1 }
}
";
    assert!(compile_message(src).contains("cannot bind"));
}

#[test]
fn destructure_rejects_unknown_field() {
    let src = "\
struct P { x: int }
fn main() -> int {
    let p = P { x: 1 };
    match p { P { z } => 0, _ => 1 }
}
";
    assert!(compile_message(src).contains("has no field"));
}

#[test]
fn bare_type_path_is_not_a_pattern() {
    // 大写名字：是 struct 就是类型模式（ADR-027）；既不是 struct 也不是
    // enum 变体的名字仍然不能当模式，报错要指出三条正路。
    let src = "\
struct P { x: int }
fn main() -> int {
    let p = P { x: 1 };
    match p { Q => 0, _ => 1 }
}
";
    let msg = analyze_errors(src);
    assert!(
        msg.contains("cannot be a pattern") && msg.contains("dyn Trait"),
        "{msg}"
    );
}

#[test]
fn mod_groups_functions_and_allows_inner_calls() {
    let src = "\
mod math {
    fn double(x: int) -> int { x * 2 }
    pub fn quad(x: int) -> int { double(double(x)) }
}

fn main() -> int {
    math::quad(3)
}
";
    assert_eq!(run_int(src), 12);
}

#[test]
fn mod_holds_struct_and_impl() {
    let src = "\
mod geo {
    pub struct Point { x: int, y: int }
    impl Point {
        fn sum(self) -> int { self.x + self.y }
    }
}

fn main() -> int {
    let p = geo::Point { x: 3, y: 4 };
    p.sum()
}
";
    assert_eq!(run_int(src), 7);
}

#[test]
fn mod_nests() {
    let src = "\
mod a {
    mod b {
        pub fn deep() -> int { 42 }
    }
}

fn main() -> int {
    a::b::deep()
}
";
    assert_eq!(run_int(src), 42);
}

#[test]
fn mod_decl_loads_the_file() {
    // `mod a;` 与 `a.rua` 是同一条路：内容在子路径对应的文件里
    let loader = MemoryLoader::new(vec![
        (
            "main".to_string(),
            "mod a;\n\nfn main() -> int { a::f() }\n".to_string(),
        ),
        ("a".to_string(), "pub fn f() -> int { 7 }\n".to_string()),
    ]);
    let graph = rua::load_module_graph("main", &loader);
    let errs: Vec<_> = graph
        .modules
        .iter()
        .flat_map(|m| &m.diagnostics)
        .filter(|d| d.severity == rua::Severity::Error)
        .map(|d| d.message.clone())
        .collect();
    assert!(errs.is_empty(), "{errs:?}");

    let unit = Compiler::new(Box::new(MemoryLoader::new(Vec::new())))
        .compile_graph(&graph)
        .unwrap_or_else(|e| panic!("compilation failed: {}", e.message));
    let mut vm = Vm::new();
    match vm.call(&unit, "main::main").expect("it should work") {
        Value::Int(i) => assert_eq!(i, 7),
        other => panic!("expected int, got {other:?}"),
    }
}

#[test]
fn as_narrows_any_to_int() {
    let src = "\
fn main() -> int {
    let a: any = 41;
    let n = a as int;
    n + 1
}
";
    assert_eq!(run_int(src), 42);
}

#[test]
fn as_accepts_matching_struct() {
    let src = "\
struct Point { x: int, y: int }
impl Point { fn sum(self) -> int { self.x + self.y } }
fn wrap(v: any) -> any { v }
fn main() -> int {
    let p = wrap(Point { x: 3, y: 4 }) as Point;
    p.sum()
}
";
    assert_eq!(run_int(src), 7);
}

#[test]
fn as_rejects_wrong_scalar_and_panics() {
    let src = "\
fn main() -> int {
    let a: any = 1.9;
    let n = a as int;
    n
}
";
    let unit = unit_of(src);
    let mut vm = Vm::new();
    let e = vm.call(&unit, "main").unwrap_err();
    assert!(e.message.contains("assertion failed"), "actual: {}", e.message);
    assert!(
        e.message.contains("int"),
        "the message should name the target type: {}",
        e.message
    );
}

#[test]
fn as_any_is_a_noop() {
    let src = "\
fn main() -> int {
    let a: any = 7;
    let b = a as any;
    b as int
}
";
    assert_eq!(run_int(src), 7);
}

#[test]
fn array_element_type_feeds_checks() {
    let src = "\
fn f(a: array<int>) -> int {
    a[0] + \"x\"
}
fn main() -> int { 0 }
";
    let msg = analyze_errors(src);
    assert!(msg.contains("int"), "the element type should be inferred: {msg}");
}

#[test]
fn dict_key_type_is_checked() {
    let src = "\
fn f(m: dict<string, int>) -> int {
    m[1]
}
fn main() -> int { 0 }
";
    let msg = analyze_errors(src);
    assert!(msg.contains("string"), "the key type should be string: {msg}");
}

#[test]
fn nested_container_runs() {
    let src = "\
fn main() -> int {
    let grid: array<array<int>> = [[1, 2], [3]];
    grid[0][1]
}
";
    assert_eq!(run_int(src), 2);
}

#[test]
fn array_of_int_is_assignable_to_array() {
    let src = "\
fn take(a: array) -> int { a.len() }
fn main() -> int {
    let xs: array<int> = [1, 2];
    take(xs)
}
";
    assert_eq!(run_int(src), 2);
}

#[test]
fn as_nullable_passes_none() {
    let src = "\
struct Point { x: int, y: int }
fn maybe(flag: bool) -> any? {
    if flag { Point { x: 1, y: 2 } } else { None }
}
fn main() -> int {
    let a = maybe(false) as Point?;
    let b = maybe(true) as Point?;
    if a == None { 40 } else { 0 } + 2
}
";
    assert_eq!(run_int(src), 42);
}

// ---------------------------------------------------------------- 类型别名（ADR-014）

#[test]
fn type_alias_expands_in_signature_and_field() {
    let src = "\
type Row = array<int>;
type Grid = array<Row>;

struct Board { cells: Grid }

fn first(r: Row) -> int { r[0] }

fn main() -> int {
    let b = Board { cells: [[1, 2], [3, 4]] };
    first(b.cells[1])
}
";
    assert_eq!(run_int(src), 3);
}

#[test]
fn type_alias_works_as_cast_target() {
    let src = "\
type Row = array<int>;
fn main() -> int {
    let x: any = [7, 8];
    let r = x as Row;
    r[1]
}
";
    assert_eq!(run_int(src), 8);
}

#[test]
fn type_alias_chain_resolves() {
    let src = "\
type A = int;
type B = A;
type C = B;
fn main() -> int { let x: C = 5; x + 1 }
";
    assert_eq!(run_int(src), 6);
}

#[test]
fn type_alias_cycle_is_rejected() {
    let src = "\
type A = B;
type B = A;
fn main() { print(1); }
";
    let e = analyze_errors(src);
    assert!(e.contains("is defined in a cycle"), "actual: {e}");
}

#[test]
fn type_alias_conflicts_with_struct_name() {
    let src = "\
struct Foo { x: int }
type Foo = int;
fn main() { print(1); }
";
    let e = analyze_errors(src);
    assert!(e.contains("is defined twice"), "actual: {e}");
}

// ---------------------------------------------------------------- 静态检查补完

#[test]
fn misspelled_type_in_annotation_is_rejected() {
    let src = "\
struct Point { x: int, y: int }
fn dist(p: Piont) -> int { p.x }
fn main() -> int { dist(Point { x: 1, y: 2 }) }
";
    let e = analyze_errors(src);
    assert!(e.contains("undefined type `Piont`"), "actual: {e}");
}

#[test]
fn struct_passed_to_another_struct_is_rejected() {
    let src = "\
struct Point { x: int, y: int }
struct Plane { a: int }
fn dist(p: Point) -> int { p.x }
fn main() -> int { dist(Plane { a: 1 }) }
";
    let e = analyze_errors(src);
    assert!(
        e.contains("argument type mismatch: expected Point, found Plane"),
        "actual: {e}"
    );
}

#[test]
fn unknown_field_is_rejected() {
    let src = "\
struct Point { x: int, y: int }
fn main() -> int {
    let p = Point { x: 1, y: 2 };
    p.xx
}
";
    let e = analyze_errors(src);
    assert!(e.contains("has no field `xx`"), "actual: {e}");
}

#[test]
fn field_typo_in_struct_literal_is_rejected() {
    let src = "\
struct Point { x: int, y: int }
fn main() -> int {
    let p = Point { x: 1, z: 2 };
    p.x
}
";
    let e = analyze_errors(src);
    assert!(e.contains("has no field `z`"), "actual: {e}");
}

#[test]
fn trait_param_still_accepts_implementor() {
    let src = "\
trait Shape { fn area(self) -> int }
struct Sq { s: int }
impl Shape for Sq {
    fn area(self) -> int { self.s * self.s }
}
fn run(s: dyn Shape) -> int { s.area() }
fn main() -> int { run(Sq { s: 3 }) }
";
    assert_eq!(run_int(src), 9);
}

#[test]
fn trait_param_still_rejects_non_implementor() {
    let src = "\
trait Shape { fn area(self) -> int }
struct Sq { s: int }
impl Shape for Sq { fn area(self) -> int { self.s } }
struct Nope { v: int }
fn run(s: dyn Shape) -> int { s.area() }
fn main() -> int { run(Nope { v: 1 }) }
";
    let e = analyze_errors(src);
    assert!(e.contains("does not implement trait `Shape`"), "actual: {e}");
}

// ------------------------------------------------- ADR-015 数值转换与隐式提升

fn run_float(src: &str) -> f64 {
    let (_, v) = run_src(src);
    match v {
        Value::Float(f) => f,
        other => panic!("expected float, got {other:?}"),
    }
}

#[test]
fn to_int_truncates_toward_zero() {
    let src = "\
fn main() -> int {
    to_int(1.9) * 100 + to_int(-1.9) * 10 + to_int(2.5)
}
";
    // 1*100 + (-1)*10 + 2 = 92
    assert_eq!(run_int(src), 92);
}

#[test]
fn to_float_promotes_then_divides() {
    let src = "fn main() -> float {\n    to_float(3) / 2\n}\n";
    assert_eq!(run_float(src), 1.5);
}

#[test]
fn let_float_from_int_is_really_float() {
    // 不插 `ToFloat` 的话 `a / 2` 是整除，得到 0
    let src = "\
fn main() -> float {
    let a: float = 1;
    a / 2
}
";
    assert_eq!(run_float(src), 0.5);
}

#[test]
fn int_arg_promotes_to_float_param() {
    let src = "\
fn half(x: float) -> float {
    x / 2
}
fn main() -> float {
    half(3)
}
";
    assert_eq!(run_float(src), 1.5);
}

#[test]
fn int_return_promotes_in_float_fn() {
    let src = "\
fn one() -> float {
    1
}
fn main() -> float {
    one() / 2
}
";
    assert_eq!(run_float(src), 0.5);
}

#[test]
fn to_int_rejects_non_number() {
    let src = "fn main() -> int {\n    to_int(\"x\")\n}\n";
    let unit = unit_of(src);
    let mut vm = Vm::new();
    let e = vm.call(&unit, "main").expect_err("should fail");
    assert!(e.message.contains("to_int"), "actual: {}", e.message);
}

#[test]
fn number_annotation_accepts_int_and_float() {
    let src = "\
fn main() -> int {
    let a: number = 1;
    let b: number = 2.5;
    to_int(a) * 10 + to_int(b)
}
";
    // 10 + 2 = 12
    assert_eq!(run_int(src), 12);
}

#[test]
fn as_number_accepts_both_runtime_variants() {
    let src = "\
fn main() -> int {
    let a = 1 as number;
    let b = 2.5 as number;
    to_int(a) + to_int(b)
}
";
    assert_eq!(run_int(src), 3);
}

#[test]
fn as_number_rejects_string() {
    // 静态就能判死：`string` 不可能是 `number`，不必等到运行期
    let src = "fn main() -> number {\n    \"x\" as number\n}\n";
    let e = analyze_errors(src);
    assert!(e.contains("`as` always fails"), "actual: {e}");
}

// ------------------------------------------------- 复合赋值脱糖（字段 / 下标）

#[test]
fn field_compound_assign_works() {
    let src = "\
struct C { n: int }
fn main() -> int {
    let c = C { n: 1 };
    c.n += 10;
    c.n *= 2;
    c.n
}
";
    assert_eq!(run_int(src), 22);
}

#[test]
fn nested_field_compound_assign_works() {
    let src = "\
struct In { n: int }
struct Out { inner: In }
fn main() -> int {
    let o = Out { inner: In { n: 3 } };
    o.inner.n -= 1;
    o.inner.n
}
";
    assert_eq!(run_int(src), 2);
}

#[test]
fn index_compound_assign_works() {
    let src = "\
fn main() -> int {
    let a = [1, 2, 3];
    a[0] += 5;
    a[1] *= 3;
    a[0] * 100 + a[1]
}
";
    // a[0] = 1+5 = 6, a[1] = 2*3 = 6 → 606
    assert_eq!(run_int(src), 606);
}

#[test]
fn dict_compound_assign_works() {
    let src = "\
fn main() -> int {
    let m = #{ \"k\": 1 };
    m[\"k\"] += 41;
    m[\"k\"]
}
";
    assert_eq!(run_int(src), 42);
}

#[test]
fn string_field_compound_assign_works() {
    let src = "\
struct S { name: string }
fn main() -> int {
    let s = S { name: \"ab\" };
    s.name += \"c\";
    if s.name == \"abc\" { 1 } else { 0 }
}
";
    assert_eq!(run_int(src), 1);
}

// ------------------------------------------------- trait 契约与 as 修正

#[test]
fn as_rejects_wrong_struct_and_panics() {
    // 回归：`is_dynamic()` 曾把 `Named` 当"不确定"，`as Point` 退化成
    // 一条 `Move` —— 不比对、不 panic，ADR-012 的断言对用户类型形同虚设。
    let src = "\
struct Point { x: int }
struct Plane { z: int }
fn wrap(v: any) -> any { v }
fn main() -> int {
    let p = wrap(Plane { z: 1 }) as Point;
    p.x
}
";
    let unit = unit_of(src);
    let mut vm = Vm::new();
    let e = vm.call(&unit, "main").unwrap_err();
    assert!(e.message.contains("is not Point"), "actual: {}", e.message);
}

#[test]
fn as_trait_is_rejected_at_compile_time() {
    let src = "\
trait Shape { fn area(self) -> int }
struct Sq { s: int }
impl Shape for Sq { fn area(self) -> int { self.s } }
fn main() {
    let s = Sq { s: 1 };
    let t = s as Shape;
}
";
    let program = rua::analyze_source(src);
    let err = match Compiler::new(Box::new(MemoryLoader::new(Vec::new()))).compile(&program) {
        Ok(_) => panic!("a trait cannot be an as target, so this should fail to compile"),
        Err(e) => e,
    };
    assert!(
        err.message.contains("cannot target trait"),
        "actual: {}",
        err.message
    );
}

#[test]
fn impl_return_type_mismatch_is_rejected() {
    let src = "\
trait Shape { fn area(self) -> int }
struct Sq { s: int }
impl Shape for Sq { fn area(self) -> string { \"x\" } }
fn main() {}
";
    let e = analyze_errors(src);
    assert!(e.contains("has a mismatched return type"), "actual: {e}");
}

#[test]
fn impl_param_type_mismatch_is_rejected() {
    let src = "\
trait Scale { fn mul(self, k: float) -> int }
struct Sq { s: int }
impl Scale for Sq { fn mul(self, k: string) -> int { 0 } }
fn main() {}
";
    let e = analyze_errors(src);
    assert!(e.contains("parameter 1 has the wrong type"), "actual: {e}");
}

#[test]
fn impl_can_widen_its_signature_to_any() {
    let src = "\
trait Shape { fn area(self) -> int }
struct Sq { s: int }
impl Shape for Sq { fn area(self) -> any { 7 } }
fn main() -> int {
    let q = Sq { s: 0 };
    q.area() as int
}
";
    assert_eq!(run_int(src), 7);
}

#[test]
fn trait_object_method_returns_declared_type() {
    let src = "\
trait Shape { fn area(self) -> string }
struct Sq { s: int }
impl Shape for Sq { fn area(self) -> string { \"x\" } }
fn want_int(s: dyn Shape) -> int { s.area() }
fn main() {}
";
    let e = analyze_errors(src);
    assert!(e.contains("function return value type mismatch"), "actual: {e}");
}

#[test]
fn trait_method_arg_type_is_checked() {
    let src = "\
trait Adder { fn add(self, o: int) -> int }
struct Sq { s: int }
impl Adder for Sq { fn add(self, o: int) -> int { o } }
fn run(a: dyn Adder) -> int { a.add(\"x\") }
fn main() {}
";
    let e = analyze_errors(src);
    assert!(e.contains("argument type mismatch"), "actual: {e}");
}

#[test]
fn inherent_method_arg_type_is_checked() {
    let src = "\
struct P { x: int }
impl P { fn plus(self, n: int) -> int { self.x + n } }
fn main() -> int {
    let p = P { x: 1 };
    p.plus(\"x\")
}
";
    let e = analyze_errors(src);
    assert!(e.contains("argument type mismatch"), "actual: {e}");
}

// ------------------------------------------------- as 容器元素断言

#[test]
fn as_array_checks_every_element() {
    let src = "\
fn main() -> int {
    let x: any = [1, 2, 3];
    let a = x as array<int>;
    a.len()
}
";
    assert_eq!(run_int(src), 3);
}

#[test]
fn as_array_rejects_heterogeneous_content() {
    // 回归：`as array<int>` 以前只发一条 `IsType 0x107`，和 `array<string>`
    // 编出完全一样的字节码，元素类型被静默丢掉。
    let src = "\
fn main() -> int {
    let x: any = [1, \"s\", 3];
    let a = x as array<int>;
    a.len()
}
";
    let unit = unit_of(src);
    let mut vm = Vm::new();
    let e = vm.call(&unit, "main").unwrap_err();
    assert!(e.message.contains("is not array<int>"), "actual: {}", e.message);
}

#[test]
fn as_array_of_empty_passes() {
    let src = "\
fn main() -> int {
    let x: any = [];
    let a = x as array<int>;
    a.len()
}
";
    assert_eq!(run_int(src), 0);
}

#[test]
fn as_dict_with_type_args_checks_every_value() {
    // 曾经直接报"还没实现"：`dict<K, V>` 在运行期只能验外层容器。
    // 现在按插入顺序逐项取键值验（`DictEntry`），嵌套容器再递归。
    let src = "\
fn main() -> int {
    let x: any = #{ \"k\": 1, \"j\": 2 };
    let d = x as dict<string, int>;
    d.len()
}
";
    assert_eq!(run_int(src), 2);
}

#[test]
fn as_dict_rejects_a_bad_value() {
    let src = "\
fn main() -> int {
    let x: any = #{ \"k\": 1, \"j\": \"s\" };
    let d = x as dict<string, int>;
    d.len()
}
";
    let unit = unit_of(src);
    let mut vm = Vm::new();
    let e = vm.call(&unit, "main").unwrap_err();
    assert!(
        e.message.contains("dict<string, int>"),
        "actual: {}",
        e.message
    );
}

#[test]
fn as_dict_rejects_a_bad_key() {
    // 键也要验：`dict<int, int>` 收了一个 string 键
    let src = "\
fn main() -> int {
    let x: any = #{ \"k\": 1 };
    let d = x as dict<int, int>;
    d.len()
}
";
    let unit = unit_of(src);
    let mut vm = Vm::new();
    let e = vm.call(&unit, "main").unwrap_err();
    assert!(e.message.contains("dict<int, int>"), "actual: {}", e.message);
}

#[test]
fn as_nested_dict_checks_inner_levels() {
    // `dict<string, array<int>>`：值是数组，数组里还要全是 int
    let ok = "\
fn main() -> int {
    let x: any = #{ \"a\": [1, 2], \"b\": [3] };
    let d = x as dict<string, array<int>>;
    d[\"a\"][1]
}
";
    assert_eq!(run_int(ok), 2);

    let bad = "\
fn main() -> int {
    let x: any = #{ \"a\": [1, \"s\"] };
    let d = x as dict<string, array<int>>;
    d.len()
}
";
    let unit = unit_of(bad);
    let mut vm = Vm::new();
    let e = vm.call(&unit, "main").unwrap_err();
    assert!(
        e.message.contains("dict<string, array<int>>"),
        "actual: {}",
        e.message
    );
}

#[test]
fn as_dict_outer_must_still_be_a_dict() {
    let src = "\
fn main() -> int {
    let x: any = 5;
    let d = x as dict<string, int>;
    d.len()
}
";
    let unit = unit_of(src);
    let mut vm = Vm::new();
    let e = vm.call(&unit, "main").unwrap_err();
    assert!(
        e.message.contains("dict<string, int>"),
        "actual: {}",
        e.message
    );
}

#[test]
fn as_dict_of_empty_passes() {
    let src = "\
fn main() -> int {
    let x: any = #{};
    let d = x as dict<string, int>;
    d.len()
}
";
    assert_eq!(run_int(src), 0);
}

// ------------------------------------------------- has 断言（ADR-018）

const SHAPE_SRC: &str = "\
trait Shape {
    fn area(self) -> int
}

struct Sq { n: int }
impl Shape for Sq {
    fn area(self) -> int { self.n * self.n }
}

struct Plain { v: int }
";

#[test]
fn has_trait_returns_the_value() {
    // `has` 和 `as` 等价：断言通过后交出**原值**，不是 bool。
    let src = format!(
        "{SHAPE_SRC}\nfn main() -> int {{\n    let s: any = Sq {{ n: 3 }};\n    let t = s has Shape;\n    t.area()\n}}\n"
    );
    assert_eq!(run_int(&src), 9);
}

#[test]
fn has_trait_rejects_other_type() {
    let src = format!(
        "{SHAPE_SRC}\nfn main() -> int {{\n    let p: any = Plain {{ v: 1 }};\n    let t = p has Shape;\n    0\n}}\n"
    );
    let unit = unit_of(&src);
    let mut vm = Vm::new();
    let e = vm.call(&unit, "main").unwrap_err();
    assert!(e.message.contains("does not implement Shape"), "actual: {}", e.message);
}

#[test]
fn has_trait_unknown_name_is_compile_error() {
    let src = "fn main() -> int {\n    let x: any = 1;\n    let ok = x has Nope;\n    if ok { 1 } else { 0 }\n}\n";
    let program = rua::analyze_source(src);
    assert!(!program.is_clean(), "a misspelled trait name should be reported");
    assert!(
        program
            .diagnostics
            .iter()
            .any(|d| d.message.contains("undefined trait `Nope`")),
        "actual: {:?}",
        program
            .diagnostics
            .iter()
            .map(|d| &d.message)
            .collect::<Vec<_>>()
    );
}

#[test]
fn reflect_implements_is_gone() {
    // ADR-027 删了它：`any` 只能从 `match` 的类型模式开锁。报错要指路，不是"未知函数"。
    let src = "\
fn main() -> int {
    if reflect::implements(42, \"Shape\") { 1 } else { 0 }
}
";
    let msg = compile_message(src);
    assert!(msg.contains("was removed"), "{msg}");
    assert!(msg.contains("match"), "{msg}");
}

#[test]
fn has_trait_works_across_modules() {
    // impl 写在 `b`，消费在 `main` —— descriptor 是 `Box::leak` 的 `&'static`，
    // 必须在建它之前就看到全图的 `impl`，这是"全程序 impl 表"的意义。
    let loader = MemoryLoader::new(vec![
        (
            "main".to_string(),
            "use b;\n\nfn main() -> int {\n    let s: any = b::Sq { n: 5 };\n    let ok = s has b::Shape;\n    ok.area()\n}\n".to_string(),
        ),
        (
            "b".to_string(),
            "pub trait Shape {\n    fn area(self) -> int\n}\n\npub struct Sq { n: int }\n\nimpl Shape for Sq {\n    fn area(self) -> int { self.n }\n}\n".to_string(),
        ),
    ]);
    let graph = rua::load_module_graph("main", &loader);
    assert!(!graph.has_errors());
    let unit = Compiler::new(Box::new(MemoryLoader::new(Vec::new())))
        .compile_graph(&graph)
        .unwrap_or_else(|e| panic!("compilation failed: {}", e.message));
    let mut vm = Vm::new();
    match vm.call(&unit, "main::main").expect("main should run") {
        Value::Int(v) => assert_eq!(v, 5),
        other => panic!("unexpected value {:?}", other),
    }
}

#[test]
fn dict_has_method_is_not_has_syntax() {
    // `has` 是上下文关键字：`.` 后面是方法名，不能被断言语法抢走。
    let src = "\
fn main() -> int {
    let m = #{ \"k\": 1 };
    if m.has(\"k\") { 1 } else { 0 }
}
";
    assert_eq!(run_int(src), 1);
}

// ------------------------------------------------- 运算符重载（ADR-019）

const VEC2_SRC: &str = r#"
trait Add {
    fn add(self, other: Vec2) -> Vec2
}
trait Mul {
    fn mul(self, k: int) -> Vec2
}

struct Vec2 { x: int, y: int }

impl Add for Vec2 {
    fn add(self, other: Vec2) -> Vec2 {
        Vec2 { x: self.x + other.x, y: self.y + other.y }
    }
}

impl Mul for Vec2 {
    fn mul(self, k: int) -> Vec2 {
        Vec2 { x: self.x * k, y: self.y * k }
    }
}
"#;

fn vec2_main(body: &str) -> String {
    format!("{VEC2_SRC}\nfn main() -> int {{\n{body}\n}}\n")
}

#[test]
fn op_overload_add_uses_impl() {
    let src = vec2_main(
        "    let a = Vec2 { x: 1, y: 2 };\n    let b = Vec2 { x: 10, y: 20 };\n    let c = a + b;\n    c.x * 100 + c.y",
    );
    assert_eq!(run_int(&src), 1122);
}

#[test]
fn op_overload_mul_with_scalar() {
    let src = vec2_main("    let c = Vec2 { x: 1, y: 2 } * 3;\n    c.x * 100 + c.y");
    assert_eq!(run_int(&src), 306);
}

#[test]
fn op_overload_chains() {
    // `(a + b) + b`：左边是 `Binary`，类型只能来自已落槽的标注
    let src = vec2_main(
        "    let a = Vec2 { x: 1, y: 2 };\n    let b = Vec2 { x: 10, y: 20 };\n    let e = a + b + b;\n    e.x",
    );
    assert_eq!(run_int(&src), 21);
}

#[test]
fn op_overload_add_assign() {
    // `+=` 也走重载，而且 self 必须先就位再求右边
    let src = vec2_main(
        "    let a = Vec2 { x: 1, y: 2 };\n    a += Vec2 { x: 10, y: 20 };\n    a.x * 100 + a.y",
    );
    assert_eq!(run_int(&src), 1122);
}

#[test]
fn builtin_arithmetic_still_works() {
    // 没有 impl 的类型必须沿旧路径，不能被特化波及
    assert_eq!(run_int("fn main() -> int {\n    1 + 2 * 3\n}\n"), 7);
}

#[test]
fn op_overload_across_modules() {
    // impl 写在 geo，`+` 在 main —— 方法表按全图找，不是只认本模块
    let main = "use geo;\n\nfn main() -> int {\n    let a = geo::Vec2 { x: 1, y: 2 };\n    let b = geo::Vec2 { x: 10, y: 20 };\n    let c = a + b;\n    let d = c + b + b;\n    d.x * 100 + d.y\n}\n";
    let loader = MemoryLoader::new(vec![
        ("main".to_string(), main.to_string()),
        ("geo".to_string(), VEC2_SRC.to_string()),
    ]);
    let graph = rua::load_module_graph("main", &loader);
    assert!(
        !graph.has_errors(),
        "{:?}",
        graph
            .modules
            .iter()
            .flat_map(|m| &m.diagnostics)
            .map(|d| d.message.clone())
            .collect::<Vec<_>>()
    );
    let unit = Compiler::new(Box::new(MemoryLoader::new(Vec::new())))
        .compile_graph(&graph)
        .unwrap_or_else(|e| panic!("compilation failed: {}", e.message));
    let mut vm = Vm::new();
    match vm
        .call(&unit, "main::main")
        .expect("the cross-module operator overload should work")
    {
        Value::Int(i) => assert_eq!(i, 3162),
        other => panic!("expected int, got {other:?}"),
    }
}

#[test]
fn use_binding_conflicts_with_local_name() {
    // `use a::foo;` 把 foo 搬进本模块，与本地 `fn foo` 抢同一个位置。
    // 之前不报，而且 analysis 与 emit 结论相反（编出来调的是 a 的 foo）。
    let main = "use a::foo;\n\nfn foo() -> int {\n    2\n}\n\nfn main() -> int {\n    foo()\n}\n";
    let loader = MemoryLoader::new(vec![
        ("main".to_string(), main.to_string()),
        (
            "a".to_string(),
            "pub fn foo() -> int {\n    1\n}\n".to_string(),
        ),
    ]);
    let graph = rua::load_module_graph("main", &loader);
    let msgs: Vec<String> = graph
        .modules
        .iter()
        .flat_map(|m| &m.diagnostics)
        .map(|d| d.message.clone())
        .collect();
    assert!(msgs.iter().any(|m| m.contains("is already taken by a function")), "{msgs:?}");
}

// ------------------------------------------------- 类型身份（ADR-023）

const GEO1_SRC: &str = r#"
pub trait Big {}

pub struct Vec2 { x: int }

impl Vec2 {
    fn tag(self) -> int { 1 }
}

impl Big for Vec2 {}

impl Add for Vec2 {
    fn add(self, o: Vec2) -> Vec2 { Vec2 { x: self.x + o.x } }
}

pub fn mk(n: int) -> Vec2 { Vec2 { x: n } }
"#;

const GEO2_SRC: &str = r#"
pub trait Small {}

pub struct Vec2 { a: int }

impl Vec2 {
    fn tag(self) -> int { 2 }
}

impl Small for Vec2 {}

impl Add for Vec2 {
    fn add(self, o: Vec2) -> Vec2 { Vec2 { a: self.a * o.a } }
}

pub fn mk(n: int) -> Vec2 { Vec2 { a: n } }
"#;

fn graph_of(main: &str, others: &[(&str, &str)]) -> rua::ModuleGraph {
    let mut files = vec![("main".to_string(), main.to_string())];
    files.extend(others.iter().map(|(n, s)| (n.to_string(), s.to_string())));
    let loader = MemoryLoader::new(files);
    rua::load_module_graph("main", &loader)
}

fn messages(graph: &rua::ModuleGraph) -> Vec<String> {
    graph
        .modules
        .iter()
        .flat_map(|m| &m.diagnostics)
        .map(|d| d.message.clone())
        .collect()
}

#[test]
fn same_type_name_in_two_modules_stays_apart() {
    // 两个模块各有一个 `Vec2`：字段、方法、`impl Add`、`has` 都各归各的。
    // 别名 `use ... as` 在 analysis 与 emit 两侧都要解析到全名。
    let main = "\
use geo1::Vec2 as V1;
use geo2::Vec2 as V2;
use geo1::Big;

fn main() -> int {
    let p = V1 { x: 3 };
    let q = V2 { a: 4 };
    let r = p + p;
    let s = q + q;
    let b = p has Big;
    r.x * 1000 + s.a * 100 + q.tag() * 10 + p.tag()
}
";
    let graph = graph_of(main, &[("geo1", GEO1_SRC), ("geo2", GEO2_SRC)]);
    assert!(!graph.has_errors(), "{:?}", messages(&graph));
    let unit = Compiler::new(Box::new(MemoryLoader::new(Vec::new())))
        .compile_graph(&graph)
        .unwrap_or_else(|e| panic!("compilation failed: {}", e.message));
    let mut vm = Vm::new();
    match vm.call(&unit, "main::main").expect("two same-named types should stay separate") {
        // r.x = 6、s.a = 16、q.tag() = 2、p.tag() = 1
        Value::Int(i) => assert_eq!(i, 6 * 1000 + 16 * 100 + 2 * 10 + 1),
        other => panic!("expected int, got {other:?}"),
    }
}

#[test]
fn mod_inner_type_shadows_outer() {
    // `mod a` 里写 `Point` 先找 `a::Point`：外层也有一个同名类型时不能抢走
    let src = "\
struct Point { y: int }

mod a {
    pub struct Point { x: int }
    pub fn mk() -> Point { Point { x: 7 } }
}

fn main() -> int {
    a::mk().x
}
";
    assert_eq!(run_int(src), 7);
}

#[test]
fn duplicate_impl_in_another_module_is_reported() {
    // `impl Vec2 {}` 只能有一个，写在哪个模块都算 —— 且报在后写的这边
    let main = "\
use geo1::Vec2;
use geo1::Big;

impl Vec2 {
    fn tag(self) -> int { 99 }
}

impl Big for Vec2 {}

fn main() -> int { Vec2 { x: 1 }.tag() }
";
    let graph = graph_of(main, &[("geo1", GEO1_SRC)]);
    let msgs = messages(&graph);
    assert!(
        msgs.iter().filter(|m| m.contains("already implements it")).count() == 2,
        "{msgs:?}"
    );
    // 报在后写的那边（main），不是定义方
    let reported_in_main = graph
        .modules
        .iter()
        .filter(|m| m.logical == "main")
        .flat_map(|m| &m.diagnostics)
        .any(|d| d.message.contains("already implements it"));
    assert!(reported_in_main, "{:?}", messages(&graph));
}

#[test]
fn display_and_reflect_name_use_short_name() {
    // 类型身份是全名，但给人看的地方打短名
    let src = "\
struct Point { x: int }

fn main() -> string {
    let p = Point { x: 1 };
    print(p);
    reflect::name(reflect::type_of(p))
}
";
    let unit = unit_of(src);
    let mut vm = Vm::new();
    match vm.call(&unit, "main").expect("the run should not fail") {
        v @ Value::Str(_) => assert_eq!(vm.display_value(&v), "Point"),
        other => panic!("expected string, got {other:?}"),
    }
}

#[test]
fn op_overload_checks_operand_type() {
    // 左操作数决定走哪个 `add`，右操作数必须和它的第二个形参对得上。
    // 两个模块各有一个 `Vec2`、字段名还撞上（都叫 x）时，以前会静默算出
    // `p.x + q.x` —— 值完全错，但不报错。
    let main = "\
use geo1::Vec2 as V1;
use geo2::Vec2 as V2;

fn main() -> int {
    let p = V1 { x: 3 };
    let q = V2 { a: 4 };
    (p + q).x
}
";
    let graph = graph_of(main, &[("geo1", GEO1_SRC), ("geo2", GEO2_SRC)]);
    assert!(!graph.has_errors(), "{:?}", messages(&graph));
    let e = Compiler::new(Box::new(MemoryLoader::new(Vec::new())))
        .compile_graph(&graph)
        .err()
        .expect("a wrong right-hand operand type should fail at compile time");
    assert!(e.message.contains("the second parameter of"), "{}", e.message);
}

#[test]
fn op_overload_allows_declared_cross_type_operand() {
    // 形参真写成对方类型时，跨类型加法是合法的，不能被上面的检查误伤
    let a = "\
pub struct A { x: int }
pub struct B { y: int }

impl Add for A {
    fn add(self, o: B) -> A { A { x: self.x + o.y } }
}
";
    let main = "\
use a::{A, B};

fn main() -> int {
    let s = A { x: 3 } + B { y: 4 };
    s.x
}
";
    let loader = MemoryLoader::new(vec![
        ("main".to_string(), main.to_string()),
        ("a".to_string(), a.to_string()),
    ]);
    let graph = rua::load_module_graph("main", &loader);
    assert!(!graph.has_errors(), "{:?}", messages(&graph));
    let unit = Compiler::new(Box::new(MemoryLoader::new(Vec::new())))
        .compile_graph(&graph)
        .unwrap_or_else(|e| panic!("compilation failed: {}", e.message));
    let mut vm = Vm::new();
    match vm.call(&unit, "main::main").expect("the cross-type overload should work") {
        Value::Int(i) => assert_eq!(i, 7),
        other => panic!("expected int, got {other:?}"),
    }
}

#[test]
fn op_overload_accepts_bare_name_for_qualified_param() {
    // 签名侧的类型名被规范成全名（`main::Vec2`），而 `p + q` 右操作数是字面量
    // 表达式写下的裸名（`Vec2`）。同一个类型的两种叫法 —— 比字符串会把完全
    // 合法的 `p + q` 判成"第二个参数不匹配"，报错里同一类型还印成两个样子。
    let src = "\
struct Vec2 { x: int, y: int }

impl Add for Vec2 {
    fn add(self, o: Vec2) -> Vec2 { Vec2 { x: self.x + o.x, y: self.y + o.y } }
}

fn main() -> int {
    let c = Vec2 { x: 1, y: 2 } + Vec2 { x: 10, y: 20 };
    c.x
}
";
    assert_eq!(run_int(src), 11);
}

#[test]
fn container_methods_have_static_return_types() {
    // `pop` 是元素类型、`keys` 是 `array<K>`：静态能给准，下游才推得动
    let src = "\
fn main() -> int {
    let a: array<int> = [1, 2];
    a.push(3);
    let v = a.pop();
    let d: dict<string, int> = #{ \"k\": 7 };
    let ks: array<string> = d.keys();
    print(ks[0]);
    v + d.len()
}
";
    assert_eq!(run_int(src), 4);
}

#[test]
fn reading_missing_field_is_a_compile_error() {
    // 读一个不存在的字段（不是 struct 字面量缺字段）以前漏成
    // "名字 `y` 不在符号表里（编译器内部错误）"
    let src = "\
struct Point { x: int }

fn main() -> int {
    let p = Point { x: 1 };
    p.y
}
";
    let program = rua::analyze_source(src);
    match Compiler::new(Box::new(MemoryLoader::new(Vec::new()))).compile(&program) {
        Err(e) => assert!(e.message.contains("has no field"), "{}", e.message),
        Ok(_) => panic!("`p.y` should fail to compile"),
    }
}

// ---------------------------------------------------------------- enum

/// 单元变体拼成 `Object { desc: T, $tag: k }`，tag 按声明顺序从 0 编。
///
/// 断言合成 `0*100 + 1*10 + 2 == 12`：三个值同时对上，才能一并覆盖
/// "从 0 起编""递增""不按名字排序"这三件事。
#[test]
fn enum_unit_variant_carries_tag() {
    let src = r#"
enum Suit { Hearts, Spades, Clubs }
fn tag(s: Suit) -> int {
    reflect::get(s, "$tag") as int
}
fn main() -> int {
    tag(Suit::Hearts) * 100 + tag(Suit::Spades) * 10 + tag(Suit::Clubs)
}
"#;
    assert_eq!(run_int(src), 12);
}

/// 变体值就是那个 enum 类型的对象：`type_of` / `as` / 标注都认它。
#[test]
fn enum_variant_is_its_enum_type() {
    let src = r#"
enum Suit { Hearts, Spades }
fn main() -> string {
    let s: Suit = Suit::Spades;
    let t = s as Suit;
    reflect::name(reflect::type_of(t))
}
"#;
    let (vm, v) = run_src(src);
    assert_eq!(vm.display_value(&v), "Suit");
}

/// 字段区只有 `$tag` —— 载荷还没接，单元变体不该凭空多出字段。
#[test]
fn enum_unit_variant_has_only_tag_field() {
    let src = r#"
enum Suit { Hearts, Spades }
fn main() -> int {
    let f = reflect::fields(reflect::type_of(Suit::Hearts));
    let n = 0;
    for x in f {
        n = n + 1;
    }
    n
}
"#;
    assert_eq!(run_int(src), 1);
}

/// 变体名写错：报"没有变体"并列出全部，而不是笼统的"未知名字"。
#[test]
fn enum_unknown_variant_is_reported() {
    let msg = compile_err("enum S { A, B }\nfn main() {\n    let x = S::C;\n}\n");
    assert!(
        msg.contains("has no variant `C`") && msg.contains("A, B"),
        "{msg}"
    );
}

/// 元组载荷按位置写进 `$0` / `$1`，`$tag` 同时写。
#[test]
fn enum_tuple_payload_is_stored() {
    let src = r#"
enum Msg { Quit, Move(int, int) }
fn main() -> int {
    let m = Msg::Move(3, 4);
    (reflect::get(m, "$0") as int) * 10 + (reflect::get(m, "$1") as int)
}
"#;
    assert_eq!(run_int(src), 34);
}

/// 结构变体的字段名直接可用，和 struct 共用同一个字段区。
///
/// `p.x` 静态是 `any`（其它变体没有 `x`，可能读到空槽），所以进 `int`
/// 运算前要 `as int` —— 这正是半强类型该有的样子。
#[test]
fn enum_struct_payload_uses_field_names() {
    let src = r#"
enum Msg { Quit, Point { x: int, y: int } }
fn main() -> int {
    let p = Msg::Point { x: 7, y: 8 };
    (p.x as int) * 10 + (p.y as int)
}
"#;
    assert_eq!(run_int(src), 78);
}

/// 载荷的个数与类型都要对得上。
#[test]
fn enum_payload_arity_and_type_are_checked() {
    let arity = compile_err("enum M { Move(int, int) }\nfn main() {\n    let m = M::Move(1);\n}\n");
    assert!(
        arity.contains("takes 2 payload(s)") && arity.contains("got 1"),
        "{arity}"
    );

    let ty =
        compile_err("enum M { Move(int, int) }\nfn main() {\n    let m = M::Move(\"a\", 1);\n}\n");
    assert!(ty.contains("payload type mismatch"), "{ty}");
}

/// 结构变体的字段多了或少了，都要点名是哪个变体。
#[test]
fn enum_struct_payload_fields_are_checked() {
    let miss = compile_err(
        "enum M { P { x: int, y: int } }\nfn main() {\n    let p = M::P { x: 1 };\n}\n",
    );
    assert!(
        miss.contains("is missing field y") && miss.contains("M::P"),
        "{miss}"
    );

    let extra =
        compile_err("enum M { P { x: int } }\nfn main() {\n    let p = M::P { x: 1, z: 2 };\n}\n");
    assert!(extra.contains("has no field `z`"), "{extra}");
}

/// 括号写错：元组变体用了 `{}`、结构变体用了 `()`，都要指出该用哪种。
#[test]
fn enum_variant_brackets_are_checked() {
    let a = compile_err("enum M { Move(int) }\nfn main() {\n    let m = M::Move { a: 1 };\n}\n");
    assert!(a.contains("is not a struct variant"), "{a}");

    let b = compile_err("enum M { P { x: int } }\nfn main() {\n    let p = M::P(1);\n}\n");
    assert!(b.contains("is a struct variant"), "{b}");
}

/// 四种变体在同一个 match 里各自命中。
#[test]
fn enum_match_dispatches_variants() {
    let src = r#"
enum Msg { Quit, Move(int, int), Say(string), Point { x: int, y: int } }
fn label(m: Msg) -> string {
    match m {
        Msg::Quit => "quit",
        Msg::Move(a, b) => "move",
        Msg::Say(s) => s,
        Msg::Point { x, y } => "point",
        _ => "?",
    }
}
fn main() -> int {
    let ok = 0;
    if label(Msg::Quit) == "quit" { ok = ok + 1; }
    if label(Msg::Move(1, 2)) == "move" { ok = ok + 1; }
    if label(Msg::Say("hi")) == "hi" { ok = ok + 1; }
    if label(Msg::Point { x: 3, y: 4 }) == "point" { ok = ok + 1; }
    ok
}
"#;
    assert_eq!(run_int(src), 4);
}

/// 载荷绑定拿的是**声明里的类型**，不是 `any`：`a + b` 不用写 `as`。
#[test]
fn enum_payload_binds_with_declared_type() {
    let src = r#"
enum Msg { Move(int, int), Point { x: int, y: int } }
fn sum(m: Msg) -> int {
    match m {
        Msg::Move(a, b) => a + b,
        Msg::Point { x, y } => x * y,
        _ => 0,
    }
}
fn main() -> int {
    sum(Msg::Move(3, 4)) * 100 + sum(Msg::Point { x: 5, y: 6 })
}
"#;
    assert_eq!(run_int(src), 730);
}

/// 载荷位置能放任意子模式：字面量、或模式都行。
#[test]
fn enum_payload_subpattern_works() {
    let src = r#"
enum Msg { Move(int, int) }
fn f(m: Msg) -> string {
    match m {
        Msg::Move(a, 0) => "y0",
        Msg::Move(1 | 3, b) => "x13",
        Msg::Move(a, b) => "other",
        _ => "?",
    }
}
fn main() -> int {
    let ok = 0;
    if f(Msg::Move(7, 0)) == "y0" { ok = ok + 1; }
    if f(Msg::Move(3, 5)) == "x13" { ok = ok + 1; }
    if f(Msg::Move(7, 5)) == "other" { ok = ok + 1; }
    ok
}
"#;
    assert_eq!(run_int(src), 3);
}

/// 变体模式的诊断：变体名错、载荷个数错、单元变体也写了括号。
#[test]
fn enum_pattern_diagnostics() {
    let bad_var =
        compile_err("enum M { A, B(int) }\nfn main() {\n    match M::A { M::C => 0, _ => 1 }\n}\n");
    assert!(bad_var.contains("has no variant `C`"), "{bad_var}");

    let arity = compile_err(
        "enum M { B(int, int) }\nfn main() {\n    match M::B(1, 2) { M::B(a) => 0, _ => 1 }\n}\n",
    );
    assert!(arity.contains("has 2 payload(s)"), "{arity}");

    let unit =
        compile_err("enum M { A }\nfn main() {\n    match M::A { M::A(x) => 0, _ => 1 }\n}\n");
    assert!(unit.contains("is not a tuple variant"), "{unit}");
}

/// 变体列全就不需要 `_`：enum 的变体集合是编译期封闭的。
#[test]
fn enum_exhaustive_needs_no_wildcard() {
    let src = r#"
enum Msg { Quit, Move(int, int), Say(string), Point { x: int, y: int } }
fn label(m: Msg) -> string {
    match m {
        Msg::Quit => "quit",
        Msg::Move(a, b) => "move",
        Msg::Say(s) => s,
        Msg::Point { x, y } => "point",
    }
}
fn main() -> int {
    let ok = 0;
    if label(Msg::Quit) == "quit" { ok = ok + 1; }
    if label(Msg::Move(1, 2)) == "move" { ok = ok + 1; }
    if label(Msg::Say("hi")) == "hi" { ok = ok + 1; }
    if label(Msg::Point { x: 3, y: 4 }) == "point" { ok = ok + 1; }
    ok
}
"#;
    assert_eq!(run_int(src), 4);
}

/// 漏一个变体就报，并点名漏的是谁。
#[test]
fn enum_missing_variant_is_named() {
    let e = compile_err(
        "enum Msg { Quit, Move(int, int), Say(string) }\n\
         fn f(m: Msg) -> int {\n    match m {\n        Msg::Quit => 0,\n        \
         Msg::Move(a, b) => 1,\n    }\n}\nfn main() { }\n",
    );
    assert!(e.contains("is not exhaustive"), "{e}");
    assert!(e.contains("`Say`"), "{e}");
}

/// `Msg?` 可能是 `None`，那是变体表之外的另一个值，所以仍要 `_`。
#[test]
fn enum_nullable_still_needs_wildcard() {
    let e = compile_err(
        "enum Msg { Quit, Move(int, int) }\n\
         fn f(m: Msg?) -> int {\n    match m {\n        Msg::Quit => 0,\n        \
         Msg::Move(a, b) => 1,\n    }\n}\nfn main() { }\n",
    );
    assert!(e.contains("is not exhaustive"), "{e}");
}

/// 载荷里带了子模式只盖住一部分值，不能凑穷尽。
#[test]
fn enum_payload_subpattern_never_covers() {
    let e = compile_err(
        "enum Msg { Quit, Move(int, int) }\n\
         fn f(m: Msg) -> int {\n    match m {\n        Msg::Quit => 0,\n        \
         Msg::Move(0, b) => 1,\n        Msg::Move(a, 0) => 2,\n    }\n}\nfn main() { }\n",
    );
    assert!(e.contains("is not exhaustive"), "{e}");
    assert!(e.contains("`Move`"), "{e}");
}

/// 同一变体被两个分支完整覆盖：后一个永不命中。
#[test]
fn enum_duplicate_variant_arm_is_reported() {
    let e = compile_err(
        "enum Msg { Quit, Move(int, int) }\n\
         fn f(m: Msg) -> int {\n    match m {\n        Msg::Quit => 0,\n        \
         Msg::Quit => 1,\n        Msg::Move(a, b) => 2,\n    }\n}\nfn main() { }\n",
    );
    assert!(e.contains("can never match"), "{e}");
}

/// 或模式里每个变体都算覆盖。
#[test]
fn enum_or_pattern_contributes_coverage() {
    let src = r#"
enum M { A, B, C }
fn f(m: M) -> int {
    match m {
        M::A | M::B => 1,
        M::C => 2,
    }
}
fn main() -> int {
    f(M::A) * 100 + f(M::B) * 10 + f(M::C)
}
"#;
    assert_eq!(run_int(src), 112);
}

/// 或模式里带绑定要被拒：各分支绑到不同槽，读出来是脏的。
#[test]
fn enum_or_pattern_binding_is_rejected() {
    let e = compile_err(
        "enum M { A(int), B(int) }\n\
         fn f(m: M) -> int {\n    match m {\n        M::A(x) | M::B(x) => x,\n        _ => 0,\n    }\n}\nfn main() { }\n",
    );
    assert!(e.contains("cannot bind variables"), "{e}");
}

/// `mod` 里的 enum 用全路径构造：`m::E::A` 是三段，末段才是变体。
#[test]
fn qualified_variant_path_works() {
    let src = r#"
mod m {
    pub enum E { A, B(int) }
}
fn main() -> int {
    let a = m::E::A;
    let b = m::E::B(4);
    let x = match a {
        m::E::A => 1,
        m::E::B(n) => 0,
    };
    let y = match b {
        m::E::A => 0,
        m::E::B(n) => n,
    };
    x * 10 + y
}
"#;
    assert_eq!(run_int(src), 14);
}

/// 标准库是普通模块：`use std::result::Result;` 能加载、能构造、能 match。
///
/// 这一条同时证明了三件事：`std.*` 不再被短路、跨模块 enum 的变体表
/// 能传到引用方、`compile_graph` 给另一个模块的 enum 也建了 descriptor。
#[test]
fn std_result_is_a_real_module() {
    let src = r#"
use std::result::Result;

fn classify(r: Result) -> int {
    match r {
        Result::Ok(v) => 100,
        Result::Err(e) => 200,
    }
}

fn main() -> int {
    classify(Result::Ok(1)) + classify(Result::Err("x"))
}
"#;
    assert_eq!(run_graph_int(src), 300);
}

/// `use std::result;` 之后用模块名限定：`result::Result::Ok` 也是三段。
#[test]
fn std_module_alias_reaches_the_variant() {
    let src = r#"
use std::result;

fn main() -> int {
    let r = result::Result::Ok(7);
    match r {
        result::Result::Ok(v) => v as int,
        result::Result::Err(e) => 0,
    }
}
"#;
    assert_eq!(run_graph_int(src), 7);
}

/// `Ok` / `Err` 就是 `Result` 的变体：类型名一样，`Result::Ok` 与 `Ok` 同构。
#[test]
fn ok_and_err_are_result_variants() {
    let src = r#"
fn main() -> int {
    if reflect::name(reflect::type_of(Ok(1))) != "Result" { return 0; }
    if reflect::name(reflect::type_of(Err("x"))) != "Result" { return 0; }
    let a = Ok(1);
    let b = Result::Ok(2);
    let x = match a {
        Ok(v) => v as int,
        Err(e) => 0,
    };
    let y = match b {
        Ok(v) => v as int,
        Err(e) => 0,
    };
    x * 10 + y
}
"#;
    assert_eq!(run_graph_int(src), 12);
}

/// `print` / `to_string` 对 `Result` 走标准库的 `impl Display`。
///
/// 这一条同时证明「`.rua` 模块里的 impl 能进全程序方法表」——
/// `Result` 的 descriptor 在 `std.result` 名下，`fmt` 挂在它上面。
#[test]
fn result_display_comes_from_std() {
    let src = r#"
fn main() -> string {
    to_string(Ok(1)) + "|" + to_string(Err("boom"))
}
"#;
    let (vm, v) = run_graph_src(src);
    assert_eq!(vm.display_value(&v), "Ok(1)|Err(boom)");
}

/// `?` 不碰 `Result`：`Ok(41)?` 还是 `Ok(41)`，打印出来带 `Ok(`。
#[test]
fn try_operator_leaves_result_alone() {
    let src = r#"
fn f() -> Result { return Ok(41); }
fn g() -> any? {
    let v = f()?;
    return to_string(v);
}
fn main() -> string {
    let s = g();
    if s == None { "" } else { s as string }
}
"#;
    let (vm, v) = run_graph_src(src);
    assert_eq!(vm.display_value(&v), "Ok(41)");
}

/// 单元变体后面多写括号：它不是一个函数。
#[test]
fn enum_unit_variant_with_parens_is_reported() {
    let msg = compile_err("enum S { A }\nfn main() {\n    let x = S::A();\n}\n");
    assert!(msg.contains("is an enum variant, not a function"), "{msg}");
}

// ------------------------------------------------ std.math / std.string / std.time（ADR-037）

/// 走模块图编译一份带 std 的源码，返回错误文本（空串 = 通过）。
fn graph_err(src: &str) -> String {
    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = rua::ExternalSymbols::default();
    rua::std::declare(&mut ext);
    let graph = rua::load_module_graph_with("main", &loader, &ext);
    let msgs: Vec<String> = graph
        .modules
        .iter()
        .flat_map(|m| m.diagnostics.iter().map(|d| d.message.clone()))
        .collect();
    if !msgs.is_empty() {
        return msgs.join("\n");
    }
    let mut cc = Compiler::new(Box::new(loader));
    for h in rua::std::hosts() {
        cc = cc.with_host(h.name, h.params.len());
    }
    match cc.compile_graph(&graph) {
        Ok(_) => String::new(),
        Err(e) => e.message,
    }
}

#[test]
fn std_math_is_usable_from_scripts() {
    let src = "\
use std::math;
fn main() -> int {
    let r = math::sqrt(144.0);
    let p = math::pow(2.0, 5.0);
    if r == 12.0 && p == 32.0 { 1 } else { 0 }
}
";
    assert_eq!(run_graph_int(src), 1);
}

#[test]
fn std_string_split_and_join_round_trip() {
    let src = "\
use std::string;
fn main() -> int {
    let parts = string::split(\"a,b,c\", \",\");
    let back = string::join(parts, \"-\");
    if back == \"a-b-c\" { parts.len() } else { -1 }
}
";
    assert_eq!(run_graph_int(src), 3);
}

/// 下标是**字符**而不是字节：`"汉字"` 里 `字` 是第 1 个字符（字节偏移是 3）。
#[test]
fn std_string_index_of_counts_characters() {
    let src = "\
use std::string;
fn main() -> int {
    string::index_of(\"汉字\", \"字\")
}
";
    assert_eq!(run_graph_int(src), 1);
}

#[test]
fn std_string_parse_int_returns_none_on_bad_input() {
    let src = "\
use std::string;
fn main() -> int {
    let a = string::parse_int(\" 42 \");
    let b = string::parse_int(\"x\");
    let bad = match b { None => 1, _ => 0 };
    match a { 42 => bad, _ => 0 }
}
";
    assert_eq!(run_graph_int(src), 1);
}

#[cfg(feature = "std-time")]
#[test]
fn std_time_monotonic_never_goes_back() {
    let src = "\
use std::time;
fn main() -> int {
    let a = time::monotonic_ms();
    let b = time::monotonic_ms();
    if b >= a { 1 } else { 0 }
}
";
    assert_eq!(run_graph_int(src), 1);
}

/// 宿主函数的参数标注（ADR-035）在 std 上是真的在检查，不是写着好看。
#[test]
fn std_host_functions_are_type_checked() {
    let msg = graph_err("use std::math;\nfn main() -> int { let x = math::sqrt(\"x\"); 0 }\n");
    assert!(msg.contains("argument type mismatch"), "actual: {msg}");
}

/// 没编进来的 std 模块要**看起来不存在**：`use std::net` 报"未找到"，
/// 而不是编译通过、调用时各报一次"未知函数"（ADR-037 的 `no_std` 语义）。
///
/// 用 `net` 而不是 `io`：`io` 是 feature，workspace 里 `rua-cli` 会把它打开，
/// 这条测试就得看构建配置吃饭了。`net` 永远不做（§12.8）。
#[test]
fn missing_std_module_is_reported_at_the_use_line() {
    let msg = graph_err("use std::net;\nfn main() -> int { 0 }\n");
    assert!(
        msg.contains("std.net") && msg.contains("was not found"),
        "actual: {msg}"
    );
}

/// `min` / `max` 保留数值种类：两个 `int` 给 `int`，任一侧是 `float` 就给
/// `float`。混类型那条尤其要测 —— 走的是 `f64` 提升分支。
#[test]
fn math_min_and_max_keep_the_number_kind() {
    let src = "\
use std::math;
fn main() -> int {
    let a: int = math::min(3, 7);
    let b: float = math::max(1, 2.5);
    let c: int = math::max(-1, -9);
    if a == 3 && c == -1 && b == 2.5 { 1 } else { 0 }
}
";
    assert_eq!(run_graph_int(src), 1);
}

/// 方法形式不需要 `use std::string`：方法挂在类型上，不在模块里。
#[test]
fn string_methods_work_without_the_use() {
    let src = "\
fn main() -> int {
    let parts = \"a,b,c\".split(\",\");
    let back = parts.join(\"-\");
    if back == \"a-b-c\" && \"  汉字  \".trim() == \"汉字\" { parts.len() } else { -1 }
}
";
    assert_eq!(run_graph_int(src), 3);
}

/// 方法形式的参数类型也是真在查的（`declare_builtin_method` 那张表的作用）。
#[test]
fn string_method_arguments_are_checked() {
    let msg = graph_err("fn main() -> int { let x = \"abc\".repeat(\"x\"); 0 }\n");
    assert!(msg.contains("argument type mismatch"), "actual: {msg}");
}

/// 同一 enum 里变体重名：分析阶段就该挡。
#[test]
fn enum_duplicate_variant_is_reported() {
    let msg = compile_err("enum S { A, A }\nfn main() { }\n");
    assert!(msg.contains("redefines variant"), "{msg}");
}

// ---------------------------------------------------------------- 宿主函数（Vm::register）

/// 带宿主函数声明编译：检查与发指令两边都要知道这个名字。
fn unit_with_hosts(src: &str, hosts: &[(&str, usize, &str)]) -> std::sync::Arc<rua::Unit> {
    let mut ext = rua::ExternalSymbols::default();
    for (name, arity, ret) in hosts {
        ext.declare_host_fn_typed(name, *arity, Some(ret));
    }
    let program = rua::analyze_source_with(src, &ext);
    assert!(
        program.is_clean(),
        "the analysis pass should report nothing: {:?}",
        program
            .diagnostics
            .iter()
            .map(|d| d.message.clone())
            .collect::<Vec<_>>()
    );
    let mut cc = Compiler::new(Box::new(MemoryLoader::new(Vec::new())));
    for (name, arity, _) in hosts {
        cc = cc.with_host(*name, *arity);
    }
    cc.compile(&program)
        .unwrap_or_else(|e| panic!("compilation failed: {}", e.message))
}

#[test]
fn host_function_runs_and_returns() {
    let src = r#"
fn main() -> int {
    let a = host_add(2, 3);
    print(host_echo("hi"));
    a
}
"#;
    let unit = unit_with_hosts(src, &[("host_add", 2, "int"), ("host_echo", 1, "string")]);
    let mut vm = Vm::new();
    assert!(!vm.has_host("host_add"));
    vm.register("host_add", |_vm, args: &[Value]| match args {
        [Value::Int(a), Value::Int(b)] => Ok(Value::Int(a + b)),
        _ => Err(rua::RuaError::new(
            rua::ErrorKind::TypeMismatch,
            "host_add needs two ints",
            rua::Span::empty(),
        )),
    });
    vm.register("host_echo", |vm: &mut Vm, args: &[Value]| {
        let text = vm.host_text(&args[0]).unwrap_or("?").to_string();
        Ok(vm.host_string(&format!("<{text}>")))
    });
    assert!(vm.has_host("host_add"));
    let v = vm.call(&unit, "main").expect("the host function call should not fail");
    assert!(matches!(v, Value::Int(5)), "expected 5, got {v:?}");
}

#[test]
fn unregistered_host_function_is_a_runtime_error() {
    let src = r#"
fn main() -> int {
    host_add(1, 2)
}
"#;
    let unit = unit_with_hosts(src, &[("host_add", 2, "int")]);
    let mut vm = Vm::new();
    let e = vm.call(&unit, "main").expect_err("an unregistered call should fail");
    assert!(
        e.message.contains("host_add"),
        "the error should name it: {}",
        e.message
    );
}

#[test]
fn host_function_arity_is_checked_at_compile_time() {
    let mut ext = rua::ExternalSymbols::default();
    ext.declare_host_fn("host_add", 2);
    let program = rua::analyze_source_with("fn main() -> int { host_add(1, 2, 3) }", &ext);
    assert!(!program.is_clean(), "three arguments should not pass");
}

#[test]
fn host_function_param_types_are_checked() {
    // 不标注参数类型时 `clock("x")` 编译期一句话不说，要到宿主里才由
    // `vm.host_text(&args[0])` 发现 —— 错误位置从"你写错的那一行"挪到了
    // "宿主函数内部"。语言侧能查就查（ADR-034）。
    let mut ext = rua::ExternalSymbols::default();
    ext.declare_host_fn_full("clock", &["int"], Some("int"));

    let bad = rua::analyze_source_with("fn main() -> int { clock(\"x\") }", &ext);
    let msg: Vec<_> = bad.diagnostics.iter().map(|d| d.message.clone()).collect();
    assert!(!bad.is_clean(), "passing a string should not pass");
    assert!(
        msg.iter().any(|m| m.contains("argument type mismatch")),
        "actual: {msg:?}"
    );

    let good = rua::analyze_source_with("fn main() -> int { clock(1) }", &ext);
    let msg: Vec<_> = good.diagnostics.iter().map(|d| d.message.clone()).collect();
    assert!(good.is_clean(), "passing an int should pass: {msg:?}");
}

#[test]
fn host_function_param_types_support_containers() {
    // 类型串按源码的样子写：嵌套容器的元素类型也要生效
    let mut ext = rua::ExternalSymbols::default();
    ext.declare_host_fn_full("sum_all", &["array<int>"], Some("int"));

    let bad = rua::analyze_source_with("fn main() -> int { sum_all([\"s\"]) }", &ext);
    let msg: Vec<_> = bad.diagnostics.iter().map(|d| d.message.clone()).collect();
    assert!(!bad.is_clean(), "array<string> must not enter array<int>: {msg:?}");

    let good = rua::analyze_source_with("fn main() -> int { sum_all([1, 2]) }", &ext);
    let msg: Vec<_> = good.diagnostics.iter().map(|d| d.message.clone()).collect();
    assert!(good.is_clean(), "array<int> should pass: {msg:?}");
}

#[test]
fn host_function_param_any_accepts_everything() {
    // `any` 与"不标注"等价：宿主想自己判断的时候用它
    let mut ext = rua::ExternalSymbols::default();
    ext.declare_host_fn_full("log", &["any"], None);
    let p = rua::analyze_source_with(
        "fn main() { log(1); log(\"s\"); log(#{ \"a\": 1 }); log([1]); }",
        &ext,
    );
    let msg: Vec<_> = p.diagnostics.iter().map(|d| d.message.clone()).collect();
    assert!(p.is_clean(), "{msg:?}");
}

// ------------------------------------------------ has 与结构化能力同一个判据（ADR-034）

#[test]
fn has_accepts_a_method_only_implementation() {
    // `+` 只按方法名找 `add`（ADR-027 的"按名字"），`has Add` 若只认声明，
    // 同一个类型就会在 `+` 上能算、在 `has Add` 上是假 —— 同一件事两个答案。
    let src = "\
struct V { x: int }
impl V { fn add(self, o: V) -> V { V { x: self.x + o.x } } }
fn main() -> int {
    let v = V { x: 1 };
    let w = V { x: 2 };
    // 运算符重载的静态结果类型是动态的（ADR-027 遗留），所以这里靠 `as int`
    // 断言取值——同时也顺带证明 `s` 真的是那个 struct，字段读得出来。
    let s = v + w;
    let same: V = v has Add;
    print(same.x);
    s.x as int
}
";
    assert_eq!(run_int(src), 3);
}

#[test]
fn has_rejects_traits_no_syntax_would_call() {
    // `Drop` 没有语法结构隐式调用它，凭一个同名方法就说"实现了"是在说假话
    let src = "\
struct V { x: int }
impl V { fn add(self, o: V) -> V { V { x: self.x + o.x } } }
fn main() -> int {
    let v = V { x: 1 };
    let d: V = v has Drop;
    d.x
}
";
    let unit = unit_of(src);
    let mut vm = Vm::new();
    let e = vm.call(&unit, "main").expect_err("the assertion should fail");
    assert!(e.message.contains("Drop"), "actual: {}", e.message);
}

/// `array` → `array<T>` 隐式传参要报错：`array` 的元素类型未知，放进去等于
/// 让 `take` 里的每个 `xs[i] + 1` 都可能撞运行期类型错。
#[test]
fn bare_array_cannot_slip_into_array_of_t() {
    let src = "\
fn take(a: array<int>) -> int { a.len() }
fn main() -> int {
    let b: array = [1, 2];
    take(b)
}
";
    let err = compile_err(src);
    assert!(err.contains("element type unknown"), "actual: {err}");
    assert!(err.contains("as array<int>"), "the error should suggest a fix: {err}");
}

/// 反向仍然通：`array<int>` 进 `array` 是安全的（只丢标注，不丢元素类型）。
#[test]
fn array_of_t_still_widens_to_bare_array() {
    let src = "\
fn show(a: array) -> int { a.len() }
fn main() -> int {
    let xs: array<int> = [1, 2];
    show(xs)
}
";
    assert_eq!(run_int(src), 2);
}

/// `as array<array<int>>` 要验到最里层 —— 以前只验外层 `array`，
/// `[[1], ["s"]]` 能一路过到 `g[1][0] + 1` 才炸，报错位置离现场很远。
#[test]
fn as_nested_array_checks_inner_level() {
    let src = "\
fn main() -> int {
    let x: any = [[1], [\"s\"]];
    let g = x as array<array<int>>;
    g.len()
}
";
    let unit = unit_of(src);
    let mut vm = Vm::new();
    let e = vm.call(&unit, "main").unwrap_err();
    assert!(
        e.message.contains("is not array<array<int>>"),
        "actual: {}",
        e.message
    );
}

#[test]
fn as_nested_array_passes_on_clean_data() {
    let src = "\
fn main() -> int {
    let x: any = [[1], [2]];
    let g = x as array<array<int>>;
    g[1][0]
}
";
    assert_eq!(run_int(src), 2);
}

/// struct 的 `==` 是逐字段，不是比引用。同一份字面量写两次就该相等 ——
/// 否则 `p == P { x: 1 }` 永远是 false，而语法上看不出哪里错。
#[test]
fn struct_equality_is_field_wise() {
    let src = "\
struct P { x: int, s: string }
fn main() -> bool {
    let a = P { x: 1, s: \"a\" };
    let b = P { x: 1, s: \"a\" };
    let c = P { x: 2, s: \"a\" };
    print(a == b);
    print(a == c);
    print(a != c);
    print(a == a);
    a == b
}
";
    let (_, v) = run_src(src);
    assert!(matches!(v, Value::Bool(true)), "actual {v:?}");
}

#[test]
fn array_equality_compares_elements() {
    let src = "\
fn main() -> bool {
    print([1, 2] == [1, 2]);
    print([1, 2] == [1, 3]);
    [1, 2] == [1, 2]
}
";
    let (_, v) = run_src(src);
    assert!(matches!(v, Value::Bool(true)), "actual {v:?}");
}

/// 自引用结构不能让 `==` 或 `print` 无限递归：深度到顶就退回引用比较。
#[test]
fn self_referential_values_do_not_hang() {
    let src = "\
struct Node { next: any? }
fn main() -> int {
    let a = Node { next: None };
    let b = Node { next: None };
    a.next = b;
    b.next = a;
    print(a == b);
    print(a == a);
    print(a);
    0
}
";
    let (_, v) = run_src(src);
    assert!(matches!(v, Value::Int(0)), "actual {v:?}");
}

/// 内联 `mod` 里的 `pub` 不起作用（展平后没有独立的可见性边界），
/// 现在直接报错而不是静默无效果。
#[test]
fn inline_mod_pub_fn_is_exported() {
    // `mod` 里有独立可见性边界：`pub` 才出得去（ADR-078）
    let src = "\
mod m { pub fn f() -> int { 3 } }
fn main() -> int { m::f() }
";
    assert_eq!(run_int(src), 3);
}

#[test]
fn inline_mod_pub_mod_compiles() {
    // `pub mod b` 现在有意义：模块节点本身的一层可见性标记
    let src = "\
mod a { pub mod b { pub fn deep() -> int { 1 } } }
fn main() -> int { a::b::deep() }
";
    assert_eq!(run_int(src), 1);
}

/// 动态类型下 `print` / `to_string` / 插值都要走 `Display`：
/// `let o: any = p; print(o)` 以前打 `<P#0>`。
#[test]
fn display_works_through_any() {
    let src = "\
struct P { x: int }
impl Display for P {
    fn fmt(self) -> string { \"P({self.x})\" }
}
fn main() -> string {
    let p = P { x: 1 };
    let o: any = p;
    print(o);
    print(to_string(o));
    print(\"v={o}\");
    print([p]);
    to_string(o)
}
";
    let (_, v) = run_src(src);
    match v {
        Value::Str(_) => {}
        other => panic!("expected string, got {other:?}"),
    }
}

/// `fmt` 里 `print(self)` 是无限递归：撞到深度上限要停，不能把进程打崩。
#[test]
fn display_recursion_is_capped() {
    let src = "\
struct P { x: int }
impl Display for P {
    fn fmt(self) -> string { \"P{self}\" }
}
fn main() -> int {
    let p = P { x: 1 };
    print(p);
    0
}
";
    let (_, v) = run_src(src);
    assert!(matches!(v, Value::Int(0)), "actual {v:?}");
}

// ---------------------------------------------------------------- descriptor interner（ADR-032）

/// 类型表里按名字取 `type_id`（`Result` 也在表里，不能按下标）。
fn type_id_of(unit: &rua::Unit, short: &str) -> u32 {
    unit.types
        .iter()
        .find(|d| {
            let name = unit.symbol(d.name);
            name == short || name.ends_with(&format!("::{short}"))
        })
        .unwrap_or_else(|| panic!("no `{short}` in the type table"))
        .type_id
        .0
}

/// 同一个类型在两次编译之间必须拿到同一个 `type_id` —— 热重载的全部前提。
#[test]
fn type_id_is_stable_across_recompiles() {
    let src = "\
struct Player { hp: int, mp: int }
fn main() -> int { Player { hp: 1, mp: 2 }.hp }
";
    let a = unit_of(src);
    let b = unit_of(src);
    assert_eq!(
        type_id_of(&a, "Player"),
        type_id_of(&b, "Player"),
        "the same type got different type_ids across two builds, so a hot reload would miss every match"
    );
}

/// 布局变了就是另一个类型：新编号，旧的还留在登记簿里给老对象用。
#[test]
fn different_layout_gets_a_new_type_id() {
    let a = unit_of("struct Player { hp: int }\nfn main() -> int { 0 }");
    let b = unit_of("struct Player { hp: int, mp: int }\nfn main() -> int { 0 }");
    assert_ne!(type_id_of(&a, "Player"), type_id_of(&b, "Player"));
}

/// 方法表顺序不同也不复用：`MethodDesc.func` 是 Unit 内下标，
/// 当成同一个类型会让 `p.method()` 静默调到别的函数上。
#[test]
fn different_method_table_gets_a_new_type_id() {
    let one = unit_of(
        "\
struct P { x: int }
impl P { fn a(self) -> int { self.x } }
fn main() -> int { 0 }
",
    );
    let two = unit_of(
        "\
struct P { x: int }
impl P { fn b(self) -> int { self.x } }
fn main() -> int { 0 }
",
    );
    assert_ne!(type_id_of(&one, "P"), type_id_of(&two, "P"));
}

/// 编号不能落进内建段（`0x100..0x110`）：`IsType` 会把用户类型当成内置类型。
#[test]
fn user_type_ids_stay_out_of_the_builtin_range() {
    let unit = unit_of("struct P { x: int }\nfn main() -> int { 0 }");
    let id = type_id_of(&unit, "P");
    assert!(id >= 0x1000, "actual {id}");
}

// --------------------------------- 空容器字面量按期望类型实例化（ADR-024 补充）
//
// `[]` / `#{}` 不是"元素类型未知的值"，是"元素类型留待上下文给定"的字面量：
// `let a: array<int> = []` 应该通过，之后的 `push` 仍按 `int` 查。

#[test]
fn empty_array_literal_instantiates_from_annotation() {
    let src = "\
fn main() -> int {
    let a: array<int> = [];
    a.push(1);
    a.push(2);
    a.len()
}
";
    assert_eq!(run_int(src), 2);
}

#[test]
fn empty_dict_literal_instantiates_from_annotation() {
    let src = "\
fn main() -> int {
    let d: dict<string, int> = #{};
    d[\"x\"] = 1;
    d.len()
}
";
    assert_eq!(run_int(src), 1);
}

#[test]
fn instantiated_empty_literal_still_checks_elements() {
    let e = compile_err("fn main() {\n    let a: array<int> = [];\n    a.push(\"x\");\n}\n");
    assert!(e.contains("argument type mismatch"), "{e}");
}

#[test]
fn unknown_value_still_requires_as() {
    let e = compile_err(
        "fn f(x: any) -> any {\n    return x;\n}\n\nfn main() {\n    let a: array<int> = f([]);\n}\n",
    );
    assert!(e.contains("type is unknown"), "{e}");
}

// --------------------------------- 类型反馈旁表（feature = jit-hooks）
//
// 旁表是 JIT 的唯一第一手数据：解释器只写不读，这里确认它真的在写。

#[cfg(feature = "jit-hooks")]
#[test]
fn profile_records_hot_sites() {
    let src = "\
fn add(a: int, b: int) -> int {
    a + b
}
fn main() -> int {
    let i = 0;
    let total = 0;
    while i < 200 {
        total = add(total, i);
        i = i + 1;
    }
    total
}
";
    let (vm, _) = run_src(src);
    let slots: Vec<_> = vm
        .profiles()
        .iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .collect();
    assert!(!slots.is_empty(), "jit-hooks is on but no feedback was recorded");
    // 循环体里的 `Add` 至少被看到 200 次，且是 int + int
    let hot = slots
        .iter()
        .max_by_key(|s| s.counts[0])
        .expect("at least one site");
    assert!(hot.counts[0] >= 200, "the hottest site only counted {}", hot.counts[0]);
    assert_eq!(
        hot.dominant_pair(),
        Some((rua::core::Kind::Int, rua::core::Kind::Int)),
        "the hot site should be int + int"
    );
}

// ---------------------------------------------------------------- 标注的运行期兜底
//
// `Op::CheckType` 是 ADR-004 §6.4 的入口检查，也是 `type_meta.checked_at`
// 指向的指令。ADR-041 把它真正接上了线：静态证不了的地方才发，发了就一定会
// 在运行期执行。

#[test]
fn annotated_param_is_checked_when_the_function_escapes() {
    // `takes` 被放进字典 = 函数值逃逸，入口检查保留。
    // `array<int>` 可以退化成 `array` 再 push 进字符串：静态类型仍是 `int`，
    // 分析层看不出问题 —— 这条检查是唯一能拦住它的东西。
    let src = "\
fn takes(x: int) -> int { x * 2 }
fn main() -> int {
    let a: array<int> = [1];
    let b: array = a;
    b.push(\"s\");
    let m = #{\"f\": takes};
    let g = m[\"f\"];
    g(a[1])
}
";
    let unit = unit_of(src);
    let mut vm = Vm::new();
    let err = vm.call(&unit, "main").expect_err("should report a type mismatch");
    let text = format!("{err}");
    assert!(text.contains("int"), "the error should name the annotated type: {text}");
    assert!(text.contains("string"), "the error should name the actual type: {text}");
}

#[test]
fn type_meta_records_where_the_check_landed() {
    let src = "\
fn checked(x: int) -> int { x }
fn static_ok(x: int) -> int { x + 1 }
fn main() {
    let m = #{\"f\": checked};
    print(m.len());
}
";
    let unit = unit_of(src);
    let find = |n: &str| {
        unit.functions
            .iter()
            .find(|f| f.name.ends_with(n))
            .unwrap_or_else(|| panic!("the function table should contain {n}"))
    };
    // 逃逸的函数：参数标注有运行期检查点，`checked_at` 指向真实 ip（存的是 ip+1）
    let f = find("checked");
    let slot = f
        .type_meta
        .iter()
        .find(|s| s.slot == 0)
        .expect("parameter 0 is annotated");
    assert!(slot.checked_at > 0, "a parameter of an escaping function should have a check point");
    // 静态可证的函数：`x + 1` 两侧都是 int，不插检查，0 = 没查过
    let g = find("static_ok");
    let slot = g
        .type_meta
        .iter()
        .find(|s| s.slot == 0)
        .expect("parameter 0 is annotated");
    assert_eq!(slot.checked_at, 0, "a statically provable parameter needs no check");
}

#[test]
fn bitwise_ops_are_int_only_and_bind_like_rust() {
    // 优先级按 Rust（ADR-042）：`&` 比 `==` 紧，`<<` 比 `+` 松。
    // C 的 `a & b == 0` 读成 `a & (b == 0)`，这里不继承那个坑。
    let n = run_int(
        "\
fn main() -> int {
    let flags = 0;
    flags = flags | 1;
    flags = flags | 4;
    let a = 3 + 4 << 1;
    let b = 12 & 10 == 8;
    if b { flags + a } else { 0 }
}
",
    );
    assert_eq!(n, 5 + 14);
}

#[test]
fn bitwise_compound_assign_works_on_var_field_and_index() {
    // 位运算的复合形式（ADR-042）：脱糖成 读 → 算 → 写，左值只求值一次。
    // 三种左值各走一条 emit 路径（局部槽 / `SetFieldDyn` / `ArraySet`）。
    let n = run_int(
        "\
struct F { bits: int }

fn main() -> int {
    let x = 0;
    x |= 1;
    x |= 4;
    x &= 5;
    x ^= 8;
    x <<= 1;
    x >>= 2;
    let o = F { bits: 1 };
    o.bits <<= 3;
    let a = [1, 2];
    a[0] |= 8;
    x + o.bits + a[0]
}
",
    );
    assert_eq!(n, 6 + 8 + 9);
}

#[test]
fn bitwise_compound_assign_needs_a_lvalue() {
    let e = compile_err("fn main() -> int { 1 <<= 2; 0 }");
    assert!(e.contains("only variables can be assigned"), "{e}");
}

#[test]
fn shift_saturates_instead_of_panicking() {
    // 移量 ≥ 64 当全移出：左移得 0，算术右移得符号位
    assert_eq!(
        run_int("fn main() -> int { 1 << 70 }"),
        0,
        "a shift of 63 or more should yield 0, not panic"
    );
    assert_eq!(run_int("fn main() -> int { -8 >> 1 }"), -4);
    assert_eq!(run_int("fn main() -> int { -1 >> 70 }"), -1);
}

#[test]
fn nested_array_type_still_parses_next_to_shifts() {
    // `>>` 在表达式层才认，类型层的 `array<array<int>>` 该照旧
    let n = run_int(
        "\
fn main() -> int {
    let g: array<array<int>> = [[1, 2], [3]];
    g[0][1] + (16 >> 2)
}
",
    );
    assert_eq!(n, 2 + 4);
}

#[test]
fn string_len_and_substr_use_char_index() {
    // 口径是**字符**不是字节：中文一个字算 1，越界按 Python 切片截断。
    // 走带 std 的图：`len` / `substr` 的签名是 `std::declare` 挂上去的。
    let (_, v) = run_graph_src(
        "\
fn main() -> int {
    let s = \"中文abc\";
    let t = s.substr(2, 99);
    s.len() + t.len()
}
",
    );
    match v {
        Value::Int(i) => assert_eq!(i, 5 + 3),
        other => panic!("expected int, got {other:?}"),
    }
}

#[test]
fn none_field_access_is_a_runtime_error() {
    // `p: P?` 上取字段要有明确的运行期报错，而不是撞到 `GetFieldDyn` 里
    // 报一句内部文案（ADR-005 §3.1 的 `CheckNotNone`）
    let unit = unit_of(
        "\
struct P { x: int }
fn find(ok: bool) -> P? { if ok { P{x: 1} } else { None } }
fn main() {
    let p: P? = find(false);
    print(p.x);
}
",
    );
    let mut vm = Vm::new();
    let err = vm.call(&unit, "main").expect_err("reading a field of None should fail");
    let text = format!("{err}");
    assert!(text.contains("None"), "the error should say the value is None: {text}");
}

#[test]
fn int_methods_match_the_free_functions() {
    // `x.abs()` 和 `math::abs(x)` 是同一份实现（ADR-043）：差别只在少一次
    // 模块导入，链式调用才写得顺。
    let (_, v) = run_graph_src(
        "\
fn main() -> int {
    let n = -7;
    let a = n.abs();                 // 7
    let b = n.clamp(0, 5);           // 0
    let c = 8.clamp(0, 5);           // 5
    let d = n.max(3) + n.min(3);     // 3 + (-7)
    let e = (42).to_string().len();  // 2
    a + b + c + d + e
}
",
    );
    match v {
        Value::Int(i) => assert_eq!(i, 7 + 0 + 5 - 4 + 2),
        other => panic!("expected int, got {other:?}"),
    }
}

#[test]
fn int_clamp_rejects_reversed_bounds() {
    let unit = graph_std_unit(
        "\
fn main() {
    print(5.clamp(10, 0));
}
",
    );
    let mut vm = Vm::new();
    rua::std::install(&mut vm);
    let err = vm
        .call(&unit, "main::main")
        .expect_err("a lower bound above the upper bound should fail");
    assert!(
        err.message.contains("cannot exceed the upper bound"),
        "actual: {}",
        err.message
    );
}

#[test]
fn array_slice_returns_a_new_array() {
    // 切片是**新数组**不是视图：语言里没有引用语义，改动原数组不该影响切片
    let (_, v) = run_graph_src(
        "\
fn main() -> int {
    let xs = [10, 20, 30, 40, 50];
    let s = xs.slice(1, 3);
    xs[1] = 99;
    let t = xs.slice(3, 99);        // 越界截断：只剩两个
    s.len() * 100 + t.len() * 10 + (s[0] as int)
}
",
    );
    match v {
        Value::Int(i) => assert_eq!(i, 300 + 20 + 20),
        other => panic!("expected int, got {other:?}"),
    }
}

#[test]
fn method_on_the_wrong_builtin_type_is_a_check_error() {
    // `abs` 是 `int` 的方法，名字在全局符号表里 —— 接收者是 string 时
    // 必须在**检查期**说清楚，不能留到运行期说"宿主没挂实现"
    for (src, want) in [
        (
            "fn main() { print(\"abc\".abs()); }",
            "`string` has no method `abs`",
        ),
        (
            "fn main() { let n = 3; print(n.split(\",\")); }",
            "`int` has no method `split`",
        ),
        ("fn main() { print(1.5.split(\",\")); }", "`float` has no method `split`"),
    ] {
        let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
        let loader = rua::StdLoader::new(Box::new(inner));
        let mut ext = rua::ExternalSymbols::default();
        rua::std::declare(&mut ext);
        let graph = rua::load_module_graph_with("main", &loader, &ext);
        let text = graph
            .modules
            .iter()
            .flat_map(|m| m.diagnostics.iter().map(|d| d.message.clone()))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains(want), "expected `{want}`, got: {text}");
    }
}

#[test]
fn float_methods_cover_the_basics() {
    // `float` 的方法与 `int` 同一条机制（CORE_HOSTS + builtin_methods 签名），
    // 取整口径与 `math::*` 一致，`to_int` 是截断（向零），`abs` 保留浮点。
    let (_, v) = run_graph_src(
        "\
fn main() -> float {
    let a = (-2.7).abs();      // 2.7
    let b = (2.7).floor();     // 2
    let c = (2.1).ceil();      // 3
    let d = (9.0).sqrt();      // 3
    a + b + c + d
}
",
    );
    match v {
        Value::Float(f) => assert!((f - (2.7 + 2.0 + 3.0 + 3.0)).abs() < 1e-9, "{f}"),
        other => panic!("expected float, got {other:?}"),
    }
}

#[test]
fn float_clamp_sits_between_the_bounds_like_int_clamp() {
    // 和 `int.clamp` 对称：夹在区间内、两端各取边界值。
    let (_, v) = run_graph_src(
        "fn main() -> float { 1.5.clamp(0.0, 1.0) + (-2.0).clamp(0.0, 1.0) + (9.0).clamp(0.0, 1.0) }",
    );
    match v {
        Value::Float(f) => assert!((f - (1.0 + 0.0 + 1.0)).abs() < 1e-9, "{f}"),
        other => panic!("expected float, got {other:?}"),
    }
}

#[test]
fn float_clamp_rejects_an_inverted_range() {
    // 上下界颠倒算**写错了**，不静默夹一个值（同 `int.clamp` 的取舍）。
    let inner = MemoryLoader::new(vec![(
        "main".to_string(),
        "fn main() { print(1.5.clamp(1.0, 0.0)); }".to_string(),
    )]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = rua::ExternalSymbols::default();
    rua::std::declare(&mut ext);
    let graph = rua::load_module_graph_with("main", &loader, &ext);
    assert!(
        graph
            .modules
            .iter()
            .flat_map(|m| m.diagnostics.iter())
            .next()
            .is_none(),
        "this should be a run-time error, not a static one"
    );
    let mut cc = rua::Compiler::new(Box::new(loader));
    for h in rua::std::hosts() {
        cc = cc.with_host(h.name, h.params.len());
    }
    let unit = cc
        .with_externals(&ext)
        .compile_graph(&graph)
        .unwrap_or_else(|e| panic!("compile: {}", e.message));
    let mut vm = rua::Vm::new();
    rua::std::install(&mut vm);
    vm.attach_unit(unit.clone());
    let e = vm
        .call(&unit, "main::main")
        .expect_err("an inverted range must fail");
    assert!(
        e.message.contains("cannot exceed the upper bound"),
        "got: {}",
        e.message
    );
}

#[test]
fn float_to_int_truncates_toward_zero() {
    let (_, v) = run_graph_src("fn main() -> int { (2.7).to_int() * 10 + (-2.7).to_int() }");
    match v {
        Value::Int(i) => assert_eq!(i, 20 - 2),
        other => panic!("expected int, got {other:?}"),
    }
}

#[test]
fn dict_remove_returns_the_value_and_drops_the_key() {
    // 删掉的键不再命中；删不存在的键给 `None`（和 `has` 一样分不开"没有"
    // 与"存了 None"）。
    let (_, v) = run_graph_src(
        "\
fn main() -> int {
    let d = #{ \"a\": 1, \"b\": 2 };
    let x = d.remove(\"a\");
    let gone = d.remove(\"zz\");
    d.len() + (x as int) * 10
}
",
    );
    match v {
        Value::Int(i) => assert_eq!(i, 1 + 10),
        other => panic!("expected int, got {other:?}"),
    }
}

#[test]
fn array_map_filter_and_sort() {
    // `map` / `filter` 产出新数组，`sort` 原地改（ADR-044）。
    // 静态层推不出闭包的返回类型（形参没标注），所以元素类型是动态的 ——
    // 读出来要 `as int`，这和 `for` 的元素是 `any` 是同一件事。
    let (_, v) = run_graph_src(
        "\
fn twice(x: int) -> int { x * 2 }
fn main() -> int {
    let xs = [3, 1, 2];
    let ys = xs.map(twice);            // 具名函数有标注，元素类型推得出
    let big = ys.filter(|v| (v as int) > 2);
    let zs = [5, 3, 9];
    zs.sort();
    let desc = [5, 3, 9];
    desc.sort(|a, b| (b as int) - (a as int));
    (ys[0] as int) + big.len() + (zs[0] as int) * 100 + (desc[0] as int) * 1000
}
",
    );
    match v {
        Value::Int(i) => assert_eq!(i, 6 + 2 + 300 + 9000),
        other => panic!("expected int, got {other:?}"),
    }
}

#[test]
fn sort_rejects_mixed_elements_and_nan() {
    for (src, want) in [
        (
            "fn main() { let a = [1, \"x\"]; a.sort(); }",
            "must be all numbers or all strings",
        ),
        ("fn main() { let a = [true]; a.sort(); }", "cannot sort bool"),
        (
            "fn main() { let a = [0.0 / 0.0, 1.0]; a.sort(); }",
            "hit NaN",
        ),
    ] {
        let unit = graph_std_unit(src);
        let mut vm = Vm::new();
        rua::std::install(&mut vm);
        let err = vm.call(&unit, "main::main").expect_err("should fail at run time");
        assert!(err.message.contains(want), "actual: {}", err.message);
    }
}

#[test]
fn sort_with_a_comparator_must_return_int() {
    let inner = MemoryLoader::new(vec![(
        "main".to_string(),
        "fn main() { let a = [1, 2]; a.sort(|x, y| \"no\"); }".to_string(),
    )]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = rua::ExternalSymbols::default();
    rua::std::declare(&mut ext);
    let graph = rua::load_module_graph_with("main", &loader, &ext);
    let text = graph
        .modules
        .iter()
        .flat_map(|m| m.diagnostics.iter().map(|d| d.message.clone()))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("must return int"), "actual: {text}");
}

#[test]
fn split_lines_strips_crlf_and_the_trailing_newline() {
    let (_, v) = run_graph_src(
        "\
fn main() -> int {
    let a = \"x\\r\\ny\\n\";
    let l = a.split_lines();
    // 2 行（不是 3）：结尾的 \\n 不再多给一个空行，行尾的 \\r 已经去掉
    l.len() * 100 + l[0].len() + l[1].len() * 10 + \"\".split_lines().len()
}
",
    );
    match v {
        Value::Int(i) => assert_eq!(i, 200 + 1 + 10),
        other => panic!("expected int, got {other:?}"),
    }
}

#[test]
fn unknown_method_on_string_literal_says_so_at_check_time() {
    // 字符串字面量的接收者以前推不出类型，走了"方法名不在符号表里"的内部
    // 文案；现在 `static_ty_of` 认字面量，报的是人话。
    let inner = MemoryLoader::new(vec![(
        "main".to_string(),
        "\
fn main() {
    print(\"abc\".nope());
}
"
        .to_string(),
    )]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = rua::ExternalSymbols::default();
    rua::std::declare(&mut ext);
    let graph = rua::load_module_graph_with("main", &loader, &ext);
    let mut cc = Compiler::new(Box::new(loader));
    for h in rua::std::hosts() {
        cc = cc.with_host(h.name, h.params.len());
    }
    let err = cc
        .compile_graph(&graph)
        .err()
        .expect("an unknown method should be reported at compile time");
    let text = err.message.clone();
    assert!(
        text.contains("has no method") && text.contains("nope"),
        "the message should read well, not \"not in the symbol table\": {text}"
    );
    assert!(text.contains("string"), "the message should name the receiver type: {text}");
}

// ---------------------------------------------------------------- .ruab 镜像
//
// S1 的验收口径只有一条：**同一个程序，走源码和走产物，行为逐字节一样**。
// 所以这几个用例全部拿"原 Unit"和"解开的 Unit"对比，而不是断言镜像内部布局。

fn image_roundtrip(unit: &std::sync::Arc<rua::Unit>) -> std::sync::Arc<rua::Unit> {
    let bytes = rua::bytecode::image::encode(unit);
    let back = rua::bytecode::image::decode(&bytes).expect("an image we wrote should decode");
    std::sync::Arc::new(back)
}

/// 跑一遍并把 `print` 的输出收下来（`Vm::set_output` 是宿主的口子）。
fn run_capture(
    unit: &std::sync::Arc<rua::Unit>,
    entry: &str,
) -> (String, Result<rua::Value, String>) {
    let mut vm = Vm::new();
    rua::std::install(&mut vm);
    let buf = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let sink = buf.clone();
    vm.set_output(move |s| {
        let mut g = sink.lock().unwrap();
        g.push_str(s);
        g.push('\n');
    });
    let r = vm.call(unit, entry).map_err(|e| e.to_string());
    let text = buf.lock().unwrap().clone();
    (text, r)
}

#[test]
fn image_roundtrip_runs_the_same_program() {
    let src = "
struct P { x: int, y: int }
impl P {
    fn norm2(self) -> int { self.x * self.x + self.y * self.y }
}
enum Shape { Dot, Line(int) }
fn classify(n: int) -> string {
    match n { 0 => \"zero\", 1 => \"one\", _ => \"many\" }
}
fn main() {
    let p = P { x: 3, y: 4 };
    let xs = [5, 3, 9, 1];
    xs.sort();
    let d = #{ \"a\": 1, \"b\": 2 };
    print(p.norm2());
    print(classify(7));
    print(xs);
    print(d.has(\"a\"));
    print(\"hello\".len());
    let sh = Shape::Line(3);
    print(match sh { Shape::Dot => 0, Shape::Line(n) => n });
}
";
    let unit = graph_std_unit(src);
    let back = image_roundtrip(&unit);

    let (out_a, r_a) = run_capture(&unit, "main::main");
    let (out_b, r_b) = run_capture(&back, "main::main");

    assert!(r_a.is_ok() && r_b.is_ok(), "{r_a:?} / {r_b:?}");
    assert_eq!(out_a, out_b, "the image must produce the same output as the source");
    assert_eq!(
        out_a.lines().collect::<Vec<_>>(),
        vec!["25", "many", "[1, 3, 5, 9]", "true", "5", "3"],
        "pin these values so both sides cannot drift together"
    );
}

#[test]
fn image_keeps_line_numbers_for_runtime_errors() {
    // 报错文案里带 `main:行:列`，所以行号表必须原样过一遍镜像。
    let unit = graph_std_unit(
        "
fn boom(d: int) -> int { 10 / d }
fn main() -> int { boom(0) }
",
    );
    let back = image_roundtrip(&unit);

    let (_, a) = run_capture(&unit, "main::main");
    let (_, b) = run_capture(&back, "main::main");
    let ea = a.expect_err("division by zero should fail at run time");
    let eb = b.expect_err("division by zero should fail at run time");
    assert_eq!(ea, eb, "the same artifact must report the identical message");
    assert!(
        ea.contains("2:") || ea.contains(":2"),
        "the message should carry a line number: {ea}"
    );
}

#[test]
fn image_refuses_a_byte_it_does_not_know() {
    let unit = graph_std_unit("fn main() -> int { 1 + 2 }");
    let mut bytes = rua::bytecode::image::encode(&unit);
    // 动一个字节：校验和先发现，报的是"文件坏了"而不是"未知指令"。
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0x5a;
    let err = match rua::bytecode::image::decode(&bytes) {
        Ok(_) => panic!("a corrupted image must not decode"),
        Err(e) => e,
    };
    assert!(
        err.message.contains("checksum")
            || err.message.contains("unknown")
            || err.message.contains("truncated"),
        "the error should say the file is the problem: {}",
        err.message
    );
}

#[test]
#[cfg(feature = "jit-hooks")]
fn opcode_histogram_counts_what_actually_ran() {
    // 直方图是"JIT 第一版覆盖哪几条指令"的依据，所以它必须数**动态**次数，
    // 不是静态条数。这里用一个 10 轮循环把公式钉死。
    let unit = unit_of(
        "
fn main() -> int {
    let s = 0;
    let i = 0;
    while i < 10 {
        s += i;
        i += 1;
    }
    s
}
",
    );
    let mut vm = Vm::new();
    vm.set_op_stats(true);
    let v = vm.call(&unit, "main").expect("the run should not fail");
    assert!(matches!(v, Value::Int(45)), "{v:?}");

    let counts = vm.op_stats();
    let total: u64 = counts.iter().sum();
    assert!(total > 50, "ten iterations cannot run only {total} instructions");
    assert!(
        counts[rua::Op::Add as usize] >= 20,
        "`s += i` and `i += 1` run ten times each, got {}",
        counts[rua::Op::Add as usize]
    );
    assert_eq!(
        counts[rua::Op::Lt as usize],
        11,
        "`i < 10` is true ten times and false once"
    );
    // 没跑过的指令必须是 0：直方图不能靠"静态扫一遍"凑数。
    assert_eq!(counts[rua::Op::Div as usize], 0);
}

#[test]
fn same_source_compiles_to_identical_bytes_twice() {
    // 产物字节必须可复现 —— 缓存键、跨平台一致性、AOT 的增量比较全建在这条上。
    // 它曾经是坏的：`types::build` 按 `HashMap` 迭代序建类型表，每个进程随机，
    // 于是同一份源码编两次，`Unit.symbols` / `Unit.types` 的顺序都可能不同。
    let src = "
struct A { x: int }
struct B { y: int }
enum E { P, Q(int) }
fn main() -> int {
    let a = A { x: 1 };
    let b = B { y: 2 };
    a.x + b.y
}
";
    let one = rua::bytecode::image::encode(&graph_std_unit(src));
    let two = rua::bytecode::image::encode(&graph_std_unit(src));
    assert_eq!(one, two, "compiling twice in one process must give identical bytes");
}

// ---------------------------------------------------------------------------
// baseline JIT（ADR-046）：**语义必须与解释器逐字一致**
// ---------------------------------------------------------------------------

/// 同一份源码，JIT 开着跑一遍、关着跑一遍，输出与返回值都对齐。
///
/// 这是 JIT 唯一必须守的红线。覆盖面按"容易编错的地方"选：分支、回边、
/// 调用（宿主 / 内建 / Rua 函数 / 递归）、负数与浮点、除零这类**抛错路径**。
#[cfg(feature = "jit")]
fn run_capture_jit(
    unit: &std::sync::Arc<rua::Unit>,
    entry: &str,
) -> (String, Result<rua::Value, String>, usize, u64) {
    let mut vm = Vm::new();
    rua::std::install(&mut vm);
    vm.set_jit(true);
    let buf = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let sink = buf.clone();
    vm.set_output(move |s| {
        let mut g = sink.lock().unwrap();
        g.push_str(s);
        g.push('\n');
    });
    let r = vm.call(unit, entry).map_err(|e| e.to_string());
    let text = buf.lock().unwrap().clone();
    // (编了几个函数, 走了多少条指令) —— 两个数都是"这条测试有没有真的在测 JIT"
    // 的证据。第一版这里没断言：探测失败时 JIT 静默关掉，测试比的是
    // 解释器对解释器，全绿但一条机器码都没跑。
    let compiled = vm.jit_stats().map(|(c, _)| c).unwrap_or(0);
    (text, r, compiled, vm.steps())
}

#[cfg(feature = "jit")]
#[test]
fn jit_matches_the_interpreter() {
    // 每个程序都带一个"会反复跑"的循环：成本模型只编内联比例过门槛的函数，
    // 没有循环的形状会被判"编了更慢"而不编 —— 那样这条测试就退化成
    // 解释器对解释器了。下面的 `jitted.2 > 0` 就是防止这种退化。
    let programs = [
        // 算术 + 回边
        "fn main() -> int { let s = 0; let i = 0; while i < 100 { s = s + i; i = i + 1; } print(s); return 0; }",
        // 浮点：`Add` 走 helper（浮点快路径还没做），比较也是
        "fn main() -> int { let x = 0.0; let i = 0; while i < 10 { x = x + 1.5; i = i + 1; } print(x); return 0; }",
        // 负数 / 取模 / 位运算：helper 的参数映射（a/b/c/op 谁是谁）
        "fn main() -> int { let i = 0; let s = 0; while i < 50 { s = s + i; s = s ^ (i % 5); i = i + 1; } print(s); print(-7 % 3); return 0; }",
        // 递归：native 里再 `Call` 自己
        "fn fib(n: int) -> int { if n < 2 { return n; } return fib(n - 1) + fib(n - 2); }
         fn main() -> int { let i = 0; let s = 0; while i < 5 { s = s + fib(10); i = i + 1; } print(s); return 0; }",
        // 普通调用 + 参数
        "fn add(a: int, b: int) -> int { return a + b; }
         fn main() -> int { let i = 0; let s = 0; while i < 50 { s = add(s, i); i = i + 1; } print(s); return 0; }",
        // 比较组合 + 布尔
        "fn main() -> int { let i = 0; while i < 6 { let b = i > 2; if b == true { print(i); } i = i + 1; } return 0; }",
        // 短路求值（`and` / `or` 走的是分支，不是一条指令）
        "fn main() -> int { let a = 1; let b = 0; let i = 0; while i < 2 { if a > 0 { if b > 0 { print(1); } else { print(2); } } else { print(3); } i = i + 1; } return 0; }",
        // 一次都不进循环：回边一次都不走，出口仍要对
        "fn main() -> int { let s = 0; let i = 10; while i < 3 { s = s + 1; i = i + 1; } print(s); return 0; }",
        // 数组：字面量、`push`（CallMethodDyn 的 array 分支）、下标读写、`len`
        "fn main() -> int { let a: array<int> = []; let i = 0; while i < 40 { a.push(i); i = i + 1; } let s = 0; i = 0; while i < 40 { s = s + a[i]; a[i] = s % 7; i = i + 1; } print(s); print(a.len()); print(a[39]); return 0; }",
        // 对象：字面量构造、字段读写（InitField / GetFieldDyn / SetFieldDyn）
        "struct P { x: int, y: int }
         fn main() -> int { let p = P { x: 0, y: 1 }; let i = 0; while i < 40 { p.x = p.x + 2; p.y = p.y + p.x; i = i + 1; } print(p.x); print(p.y); return 0; }",
        // 字典：字面量、下标读写（ArrayGet/ArraySet 的 dict 分支）、`len`
        "fn main() -> int { let d: dict<int, int> = #{ 0: 0 }; let i = 0; while i < 40 { d[i] = i * 3; i = i + 1; } let s = 0; i = 0; while i < 40 { s = s + d[i]; i = i + 1; } print(s); print(d.len()); print(d[999]); return 0; }",
        // 字符串：拼接、`len`、`to_string` 与格式化（ConcatN / ToString）
        "fn main() -> int { let s = \"\"; let i = 0; while i < 20 { s = s + \"ab\"; i = i + 1; } print(s.len()); print(\"n=\" + s.len().to_string()); return 0; }",
    ];
    for src in programs {
        let unit = graph_std_unit(src);
        let entry = format!("{}::main", unit.name);
        let interp = run_capture(&unit, &entry);
        let jitted = run_capture_jit(&unit, &entry);
        assert_eq!(interp.0, jitted.0, "output differs:\n{src}");
        assert!(
            jitted.2 > 0,
            "no function was compiled, so this is interpreter against interpreter:\n{src}"
        );
        assert!(jitted.3 > 0, "the step count was not carried back; `h_steps` did not take effect:\n{src}");
        assert_eq!(
            interp.1.as_ref().map(|v| format!("{v:?}")).ok(),
            jitted.1.as_ref().map(|v| format!("{v:?}")).ok(),
            "return value differs:\n{src}"
        );
    }
}

/// `Result<T, E>`：两个载荷都是静态事实，不是运行期新类型。
///
/// 一起验：`Ok(3)` / `Err("x")` 自己就能推、`match` 两侧的载荷都直接带类型
/// （不用 `as`，`Err(e)` 的 `e` 能直接调方法）、只写一个参数等于 `Err` 侧不约束。
#[test]
fn result_payload_type_flows_through_match() {
    // 走带 std 的图：`e.len()` 是 std 挂在 `string` 上的方法
    let n = run_graph_int(
        "\
fn half(a: int) -> Result<int, string> {
    if a % 2 == 0 { Ok(a / 2) } else { Err(\"odd\") }
}

fn main() -> int {
    // 没有标注，载荷从 `Ok(3)` 推
    let a = Ok(3);
    let n = match a { Ok(v) => v + 1, Err(_) => 0 };
    // 标注两个参数：两侧都有类型，`Err(e)` 的 `e` 是 string
    let b: Result<int, string> = half(10);
    let m = match b { Ok(v) => v * 10, Err(e) => e.len() };
    // `Err` 侧不约束就写 `any`（不能只写一个参数）
    let c: Result<int, any> = Ok(7);
    let k = match c { Ok(v) => v, Err(_) => 0 };
    // 没标注也没注解，从函数返回类型来
    let d = half(3);
    let j = match d { Ok(v) => v, Err(e) => e.len() };
    n + m + k + j
}
",
    );
    // 4 + 50 + 7 + 3（"odd" 的长度）
    assert_eq!(n, 64);
}

/// `Result<T, E>` 当形参：置标是真的承诺，运行期那条入口检查不能拿 `type_id()=0`
/// 去比。
///
/// 以前 `check` 全过、`run` 一调就报"标注是 `#0`，实际是 `std.result::Result`" ——
/// 因为 `Result` 的载荷是纯静态事实，没有运行期 descriptor id。
#[test]
fn result_param_does_not_trip_the_entry_check() {
    let ok = run_graph_int(
        "\
fn take(r: Result<int, string>) -> int {
    match r {
        Ok(v) => v,
        Err(_) => 0,
    }
}

fn main() -> int {
    take(Ok(42))
}
",
    );
    assert_eq!(ok, 42, "the Ok side should get 42");

    let err = run_graph_int(
        "\
fn take(r: Result<int, string>) -> int {
    match r {
        Ok(v) => v,
        Err(e) => e.len(),
    }
}

fn main() -> int {
    take(Err(\"abc\"))
}
",
    );
    assert_eq!(err, 3, "the Err side should restore the payload as string");
}

/// `trait A: B` 在脚本里也是纯静态约束：`impl A for X` 要求 X 也实现 B。
#[test]
fn script_supertrait_is_a_static_requirement() {
    let e = compile_err(
        "\
trait Named { fn name(self) -> string }

trait Sized2: Named { fn size(self) -> int }

struct S { n: int }
impl Sized2 for S { fn size(self) -> int { return 1; } }

fn main() -> int { 0 }
",
    );
    assert!(
        e.contains("requires") && e.contains("Named") && e.contains("Sized2"),
        "should name the missing supertrait: {e}"
    );
}

/// 两个都实现了就通过 —— 而且只在静态检查里成立，运行期 `has` 不去查超 trait。
#[test]
fn script_supertrait_passes_when_both_are_implemented() {
    let n = run_int(
        "\
trait Named { fn name(self) -> string }

trait Sized2: Named { fn size(self) -> int }

struct S { n: int }
impl Named for S { fn name(self) -> string { return \"s\"; } }
impl Sized2 for S { fn size(self) -> int { return 41; } }

fn main() -> int {
    let s = S { n: 0 };
    s.size() + 1
}
",
    );
    assert_eq!(n, 42);
}

/// `for i in a..b`：区间当循环语法用，不物化成值。
///
/// 顺带钉住"元素类型是 `int`"：`t = t + i` 以前把 `t` 拖成 `any`，
/// 报错点跑到函数返回处（"函数返回值类型未知"）。
#[test]
fn for_over_a_range_counts_from_start_to_end() {
    let n = run_int(
        "\
fn sum_to(n: int) -> int {
    let t = 0;
    for i in 0..n { t = t + i; }
    t
}

fn main() -> int {
    let a = 0;
    for i in 1..=3 { a = a + i; }      // 含终点
    let b = 0;
    for i in 3..1 { b = b + i; }       // 起点大于终点：一轮都不进
    let c = 0;
    for i in 0..10 {                    // break / continue 照旧
        if i == 2 { continue; }
        if i == 5 { break; }
        c = c + i;
    }
    sum_to(4) * 1000 + sum_to(0) * 100 + a * 10 + b + c
}
",
    );
    // 6*1000 + 0 + 6*10 + 0 + 8
    assert_eq!(n, 6068);
}

#[test]
fn a_range_as_a_value_is_still_rejected() {
    let e = compile_err("fn main() -> int { let r = 0..3; 0 }");
    assert!(e.contains("is only allowed in `for`"), "{e}");
}

#[test]
fn result_payload_type_is_checked() {
    // 标注是契约：两侧的载荷类型不符都要当场报，而不是等运行期
    let e = compile_err("fn main() -> int { let r: Result<int, string> = Ok(\"s\"); 0 }");
    assert!(e.contains("Result<int, string>") && e.contains("Result<string"), "{e}");
    let e = compile_err("fn f() -> Result<int, string> { Err(1) }");
    assert!(e.contains("Result<int, string>") && e.contains("Result<any, int>"), "{e}");

    // 两个参数都得写：少一个、多一个都拒，不能静默接受
    let e = compile_err("fn f() -> Result<int> { Ok(1) }");
    assert!(e.contains("takes two type parameters"), "{e}");
    let e = compile_err("fn f() -> Result<int, string, bool> { Ok(1) }");
    assert!(e.contains("takes two type parameters"), "{e}");
}

#[test]
fn an_early_return_branch_is_not_a_none_value() {
    // `return` 的值类型是 `never`。以前它是 `None`，于是在 `match` 里"某分支
    // 提前 return"会被当成一个 `None` 值参与分支合并，和另一分支的 `int`
    // 不兼容，报"`match` 分支类型不一致：None / int"——正好把 `Result` 风格
    // （`None => return Err(..)`）逼回 `if` + `as`。
    let n = run_int("fn t(x: int) -> int { match x { 1 => return 99, _ => 5 } } fn main() -> int { t(1) }");
    assert_eq!(n, 99);
    let n = run_int("fn t(x: int) -> int { match x { 1 => return 99, _ => 5 } } fn main() -> int { t(2) }");
    assert_eq!(n, 5);

    // 提前 return 的那句是 `never`，`Result` 的载荷仍按另一分支推成 `int`
    let src = "\
fn p(n: int) -> Result<int, string> {
    match n {
        0 => return Err(\"零\"),
        x => Ok(x),
    }
}
fn main() -> int { match p(3) { Ok(n) => n, Err(_) => 0 } }";
    assert_eq!(run_int(src), 3);
}

#[test]
fn break_with_a_value_is_rejected() {
    // 循环不产生值。`break 5` 的 5 求值完就没了，运行期 `r` 是 `None`，
    // 而静态按 5 的类型推 —— 静默错。当场拒掉，而不是让它看起来能带值跳出。
    let e = compile_err("fn main() -> int { loop { break 5 } }");
    assert!(e.contains("a loop cannot produce a value"), "{e}");
    let e = compile_err("fn main() -> int { let i = 0; while i < 3 { break i; } 0 }");
    assert!(e.contains("a loop cannot produce a value"), "{e}");

    // 裸 `break` 当 `match` 分支时值是 `never`，不会被判成"分支类型不一致"
    let src = "\
fn f(x: int) -> int { loop { match x { 1 => break, _ => return 9 } } return 0 }
fn main() -> int { f(1) }";
    assert_eq!(run_int(src), 0);
    let src = "\
fn f(x: int) -> int { loop { match x { 1 => break, _ => return 9 } } return 0 }
fn main() -> int { f(2) }";
    assert_eq!(run_int(src), 9);
}

#[test]
fn a_none_tail_is_not_a_value_for_a_typed_return() {
    // 尾表达式是 `None`、返回类型却是具体类型：以前整条尾检查在
    // `tail.ty == Ty::None` 时跳过，于是静态通过、运行期才撞
    // "标注是 int，实际是 None"。这条诊断来自模块图的类型推导，所以走 `graph_err`。
    let e = graph_err("fn f() -> int { None }\nfn main() -> int { 0 }");
    assert!(e.contains("found `None`"), "{e}");

    // 可空返回型收 `None`；`loop { return … }` 不落空，不能误报
    assert!(graph_err("fn f() -> int? { None }\nfn main() -> int { 0 }").is_empty());
    assert_eq!(
        run_int("fn f() -> int { loop { return 3 } } fn main() -> int { f() }"),
        3
    );
}

#[test]
fn match_narrows_the_arm_after_none() {
    // `None` 臂之后，绑定臂按**非空**类型绑：`v => Ok(v)` 不再报
    // "载荷类型可能为 None"。这正是 `Result` 风格的解析函数要写的样子。
    let src = "\
use std::string;
fn p(s: string) -> Result<int, string> {
    match string::parse_int(s) {
        None => return Err(\"坏\"),
        v => Ok(v),
    }
}
fn main() -> int { match p(\"12\") { Ok(n) => n, Err(_) => 0 } }";
    assert_eq!(run_graph_int(src), 12);
}

#[test]
fn a_none_arm_merges_into_an_optional_type() {
    // `None` 臂和具体类型合并 = 那个类型 + 可空。以前这是"分支类型不一致"，
    // 于是"把缺失原样传出去"这种最常见的写法反而写不出来。
    let src = "\
use std::string;
fn p(s: string) -> string? {
    match string::parse_int(s) {
        None => None,
        v => \"{s}!\" + v.to_string(),
    }
}
fn main() -> int {
    let a = p(\"7\");
    let b = p(\"x\");
    match b { None => 1, t => 0 } + match a { None => 10, t => 0 }
}";
    assert_eq!(run_graph_int(src), 1);
}

#[test]
fn dict_get_takes_a_default_and_does_not_insert() {
    // `get(k, default)`：键在给值、不在给默认值，**不插入**键。
    // 以前只能 `if d.has(k) { .. } else { .. }` 两头写一遍。
    let src = "\
fn main() -> int {
    let d: dict<string, int> = #{};
    d[\"a\"] = 3;
    let hit = d.get(\"a\", 0);
    let miss = d.get(\"b\", 7);
    hit * 10 + miss + d.len() * 100
}";
    assert_eq!(run_int(src), 137);

    // 强制带默认值；默认值要和值类型同一条线
    let e = compile_err("fn main() -> int { let d: dict<string, int> = #{}; d.get(\"k\"); 0 }");
    assert!(e.contains("takes 2 argument(s), got 1"), "{e}");
    let e = compile_err("fn main() -> int { let d: dict<string, float> = #{}; d.get(\"k\", \"x\"); 0 }");
    assert!(e.contains("default value type mismatch"), "{e}");
}

#[test]
fn sort_by_sorts_on_a_key() {
    // `sort_by(key)`：键函数返回值，再按键的自然序**稳定**排。
    // 这比 `sort(cmp)` 少写一层"两个元素谁大"的翻来覆去。
    let src = "\
use std::string;
fn main() -> int {
    let xs = [\"bb\", \"a\", \"ccc\", \"d\"];
    xs.sort_by(|w| w.len());
    let ok = xs[0] == \"a\" && xs[1] == \"d\" && xs[2] == \"bb\" && xs[3] == \"ccc\";
    if ok { 1 } else { 0 }
}";
    assert_eq!(run_graph_int(src), 1);

    // 降序：键取负即可，不用写比较器
    let src = "\
fn main() -> int {
    let ns = [3, 1, 2];
    ns.sort_by(|x| 0 - x);
    ns[0] * 100 + ns[1] * 10 + ns[2]
}";
    assert_eq!(run_int(src), 321);

    let e = compile_err("fn main() -> int { let xs = [1]; xs.sort_by(3); 0 }");
    assert!(e.contains("takes a function"), "{e}");
}

///
/// 除零放在**热循环里面**：这样它一定是从机器码里那个 `h_arith` 抛的，
/// 而不是"函数没编、错误其实来自解释器"。
#[cfg(feature = "jit")]
#[test]
fn jit_reports_the_same_runtime_error() {
    let src = "fn main() -> int { let z = 0; let i = 0; let s = 0; while i < 50 { s = s + (10 / z); i = i + 1; } print(s); return 0; }";
    let unit = graph_std_unit(src);
    let entry = format!("{}::main", unit.name);
    let interp = run_capture(&unit, &entry);
    let jitted = run_capture_jit(&unit, &entry);
    let a = interp.1.expect_err("the interpreter should throw");
    let b = jitted.1.expect_err("the JIT should throw");
    assert_eq!(a, b, "the messages must be identical");
    assert!(jitted.2 > 0, "the function was not compiled, so this error did not come from machine code");
}

// ------------------------------------------------ 闭包捕获（ADR-082）

#[test]
fn a_closure_captures_an_enclosing_local() {
    // 以前这条直接编译失败："未知的名字 `base`"。现在按**值快照**捕获。
    let src = "\
fn main() -> int {
    let base = 10;
    let f = |x: int| -> int { x + base };
    f(5)
}";
    assert_eq!(run_graph_int(src), 15);

    // 捕获的名字参与静态类型：`base` 是 `int`，`f` 的返回也就推成 `int`
    let src = "\
fn main() -> int {
    let base = 10;
    let f = |x: int| -> int { x + base };
    f(1) + base
}";
    assert_eq!(run_graph_int(src), 21);
}

#[test]
fn a_closure_snapshots_scalars_but_shares_containers() {
    // 标量：建闭包那一刻拷一份，之后改外层变量**看不见**。
    let src = "\
fn main() -> int {
    let base = 10;
    let f = |x: int| -> int { x + base };
    base = 99;
    f(1)
}";
    assert_eq!(run_graph_int(src), 11);

    // 容器：拷的是句柄，内容改了看得见 —— 这正是"按值快照"里"值"的含义。
    let src = "\
fn main() -> int {
    let d = #{\"k\": 1};
    let peek = || d.get(\"k\", -1);
    d[\"k\"] = 42;
    peek()
}";
    assert_eq!(run_graph_int(src), 42);
}

#[test]
fn closures_per_iteration_keep_their_own_values() {
    // 每轮循环都建一个新闭包，各记各自的 `i`（按引用捕获的话这里会是 3 3 3）。
    let src = "\
fn main() -> int {
    let fs: array = [];
    for i in 0..3 {
        fs.push(|| i * 10);
    }
    let vals = fs.map(|f| f() as int);
    vals[0] * 100 + vals[1] * 10 + vals[2]
}";
    // 每轮各捕各的 `i`：0 / 10 / 20
    assert_eq!(run_graph_int(src), 0 * 100 + 10 * 10 + 20);
}

#[test]
fn a_closure_sorts_by_an_outer_dict() {
    // 本轮的目标场景：比较器要看外面那张表。以前只能把表塞进全局或者
    // 手写一遍插入排序。
    let src = "\
fn main() -> int {
    let total = #{ \"a\": 3.0, \"b\": 1.0, \"c\": 2.0 };
    let keys = [\"a\", \"b\", \"c\"];
    keys.sort(|x, y| {
        let l = total.get(x as string, 0.0);
        let r = total.get(y as string, 0.0);
        if l > r { -1 } else { 1 }
    });
    let ok = keys[0] == \"a\" && keys[1] == \"c\" && keys[2] == \"b\";
    if ok { 1 } else { 0 }
}";
    assert_eq!(run_graph_int(src), 1);
}

#[test]
fn a_closure_sees_self_of_its_method() {
    // `self` 也是被捕获的变量之一：`|x| self.total + ...` 以前会退成
    // "`self` 只出现在 impl 方法里"（闭包在 emit 里是另一个函数）。
    let src = "\
struct Acc { total: int, step: int }

impl Acc {
    fn make(self) -> function(int) -> int {
        return |x| self.total + self.step * x;
    }
    fn scaled(self, xs: array) -> array {
        return xs.map(|x| x as int * self.step);
    }
}

fn apply(f: function(int) -> int, v: int) -> int {
    return f(v);
}

fn main() -> int {
    let a = Acc { total: 100, step: 3 };
    let f = a.make();
    // 106 + 112 + [3, 6, 9] 的末项
    let xs = a.scaled([1, 2, 3]);
    f(2) + apply(f, 4) + (xs[2] as int)
}";
    assert_eq!(run_graph_int(src), 106 + 112 + 9);
}

#[test]
fn a_closure_is_a_function_value_everywhere() {
    // 类型面上就是 `function`：能当形参、能进 dict、能 `as function` 断言、
    // 能放进数组再取出来调。
    let src = "\
fn twice(f: function(int) -> int, v: int) -> int {
    return f(f(v));
}

fn main() -> int {
    let k = 4;
    let f = |x: int| -> int { x + k };
    let box = #{\"f\": f};
    let g = box[\"f\"] as function;
    let anyf: any = f;
    let arr = [f];
    let h = arr[0] as function;
    twice(f, 1) + (g(0) as int) + ((anyf as function)(0) as int) + (h(5) as int)
}";
    // 9 + 4 + 4 + 9
    assert_eq!(run_graph_int(src), 26);
}

#[test]
fn a_closure_survives_gc() {
    // 捕获的值挂在闭包的堆对象上：闭包活着，环境就得活着。
    // 不标这条边，一轮回收之后 `k` 会变成 `None`。
    let src = "\
fn main() -> int {
    let k = 7;
    let f = |x: int| -> int { x + k };
    let i = 0;
    let junk: array = [];
    while i < 3000 {
        junk.push(\"x\");
        i = i + 1;
    }
    f(1)
}";
    let unit = graph_std_unit(src);
    let entry = format!("{}::main", unit.name);
    let mut vm = Vm::new();
    rua::std::install(&mut vm);
    match vm.call(&unit, &entry).expect("it should work") {
        Value::Int(i) => assert_eq!(i, 8),
        other => panic!("expected int, got {other:?}"),
    }

    // 手动扫两轮：闭包在栈上就还在，环境里的值不能被收掉
    vm.collect();
    vm.collect();
    assert!(vm.gc_runs() >= 2, "the collector should have run");
    match vm.call(&unit, &entry).expect("the run after a collection should not fail") {
        Value::Int(i) => assert_eq!(i, 8),
        other => panic!("expected int, got {other:?}"),
    }
}

#[test]
fn assigning_to_a_captured_variable_is_rejected() {
    // 捕获是按值快照：赋值只改闭包自己那份。这种"写了但什么都没发生"
    // 必须编译期拒，而不是让人运行期找半天。
    let e = compile_message("fn main() -> int { let n = 0; let f = || { n = n + 1; n }; f() }");
    assert!(e.contains("cannot assign to a captured variable"), "{e}");

    // `+=` 走同一条路
    let e = compile_message("fn main() -> int { let n = 0; let f = || { n += 1; n }; f() }");
    assert!(e.contains("cannot assign to a captured variable"), "{e}");
}

#[test]
fn a_closure_can_shadow_a_captured_name() {
    // 函数体里 `let` 一个同名变量：它有自己的一份，不碰捕获槽。
    // 这也是一条"过近似捕获"的安全证据 —— 多收的那格会被正常遮蔽。
    let src = "\
fn main() -> int {
    let base = 10;
    let f = |x: int| -> int {
        let base = 1;
        x + base
    };
    f(2) + base
}";
    assert_eq!(run_graph_int(src), 13);
}

///
/// 建闭包的那条指令（`Op::Closure`）不在 JIT 支持面里：带闭包创建的函数
/// 整块退回解释器，所以**机器码里调闭包**这条路只能从"闭包当参数传进
/// 一个能编的函数"来走 —— 走的是 `h_call_dyn` → `op_call_dyn`，环境要
/// 在那儿铺进被调帧。这条测试就是盯这个接缝。
#[cfg(feature = "jit")]
#[test]
fn jit_calls_a_closure_the_same_way() {
    let src = "\
fn run(f: function(int) -> int, n: int) -> int {
    let i = 0;
    let s = 0;
    while i < n {
        s = s + f(i);
        i = i + 1;
    }
    s
}

fn main() -> int {
    let k = 3;
    let f = |x: int| -> int { x * k };
    // 叫够 `HOT` 次，`run` 才会真的被编出来
    let i = 0;
    let s = 0;
    while i < 20 {
        s = s + run(f, 5);
        i = i + 1;
    }
    print(s);
    run(f, 2000)
}";
    let unit = graph_std_unit(src);
    let entry = format!("{}::main", unit.name);
    let interp = run_capture(&unit, &entry);
    let jitted = run_capture_jit(&unit, &entry);
    assert_eq!(interp.0, jitted.0, "the output must match");
    let a = interp.1.expect("the interpreter should run");
    let b = jitted.1.expect("the JIT should run");
    assert_eq!(format!("{a:?}"), format!("{b:?}"), "the return values must match");
    assert!(jitted.2 > 0, "`run` compiled nothing, so the seam was not exercised");
}

// ── 命令行三件套（ADR-083）────────────────────────────────────
//
// 这三条是"能不能当命令行工具"的分界线：参数进得来、退出码出得去、
// stdin 读得着。它们只在 `rua run` 那一层看得见，所以测试也照宿主那样
// 铺一遍：`set_args` → `call` → 读 `exit_code`。

fn run_graph_with_args(src: &str, args: &[&str]) -> (Vm, Value) {
    let unit = graph_std_unit(src);
    let mut vm = Vm::new();
    rua::std::install(&mut vm);
    vm.set_args(args.iter().map(|s| s.to_string()).collect());
    let v = vm.call(&unit, "main::main").expect("the run should not fail");
    (vm, v)
}

#[cfg(feature = "host-env")]
#[test]
fn script_args_reach_std_env_args() {
    let (_, v) = run_graph_with_args(
        r#"
use std::env;

fn main() -> int {
    let argv = env::args();
    if argv.len() != 2 { return 1; }
    if (argv[0] as string) != "alpha" { return 2; }
    if (argv[1] as string) != "beta" { return 3; }
    return 42;
}"#,
        &["alpha", "beta"],
    );
    assert!(matches!(v, Value::Int(42)), "argument count and contents should reach the script in order: {v:?}");
}

#[cfg(feature = "host-env")]
#[test]
fn env_args_is_a_copy_not_the_live_list() {
    // 脚本改自己的那份不该影响下一轮：`args()` 每次都给新的数组。
    let (_, v) = run_graph_with_args(
        r#"
use std::env;

fn main() -> int {
    let a = env::args();
    a.push("injected");
    let b = env::args();
    if b.len() != 1 { return 1; }
    return 0;
}"#,
        &["only"],
    );
    assert!(matches!(v, Value::Int(0)), "the second `args()` must not see what the script wrote: {v:?}");
}

#[cfg(feature = "host-env")]
#[test]
fn std_env_var_gives_none_when_unset() {
    let (_, v) = run_graph_with_args(
        r#"
use std::env;

fn main() -> int {
    if env::var("RUA_TEST_DEFINITELY_NOT_SET_12345") != None { return 1; }
    return 0;
}"#,
        &[],
    );
    assert!(matches!(v, Value::Int(0)), "an undefined argument gives None, not an empty string: {v:?}");
}

#[cfg(feature = "host-env")]
#[test]
fn process_exit_records_the_code_and_stops_the_script() {
    let (vm, v) = run_graph_with_args(
        r#"
use std::process;

fn main() -> int {
    process::exit(7);
    return 3;
}"#,
        &[],
    );
    assert_eq!(vm.exit_code(), Some(7), "the code should land on the Vm");
    assert!(matches!(v, Value::None), "the `return 3` after `exit` must not run: {v:?}");
}

#[cfg(feature = "host-env")]
#[test]
fn process_exit_clamps_to_a_byte() {
    // OS 只认 8 位；越界就近收敛，而不是静默取模。
    let (vm, _) = run_graph_with_args(
        r#"
use std::process;

fn main() -> int {
    process::exit(300);
    return 0;
}"#,
        &[],
    );
    assert_eq!(vm.exit_code(), Some(255));

    let (vm, _) = run_graph_with_args(
        r#"
use std::process;

fn main() -> int {
    process::exit(-3);
    return 0;
}"#,
        &[],
    );
    assert_eq!(vm.exit_code(), Some(0));
}

#[test]
fn a_leftover_exit_code_does_not_swallow_the_next_error() {
    // 复用同一个 Vm：上一轮的码必须先清掉，否则本轮的真错误会被
    // "提前退出折 Ok" 吞成成功 —— 那是查不出来的静默失败。
    let ok_unit = graph_std_unit(
        r#"
fn main() -> int {
    return 0;
}"#,
    );
    let mut vm = Vm::new();
    rua::std::install(&mut vm);
    vm.request_exit(9);
    let v = vm.call(&ok_unit, "main::main").expect("it should run");
    assert!(matches!(v, Value::Int(0)), "the return value should come back: {v:?}");
    assert_eq!(vm.exit_code(), None, "a new run must not carry the previous exit code");
}

#[cfg(feature = "host-env")]
#[test]
fn std_env_script_path_is_whatever_the_host_told_it() {
    // 宿主交底就是那句路径（CLI 给绝对路径，AOT 给 exe），不交底就是 `None`。
    // "按脚本目录找资源"全靠这一条，别让它悄悄变成空串。
    let unit = graph_std_unit(
        r#"
use std::env;

fn main() -> int {
    match env::script_path() {
        None => return 1,
        p => {
            if p == "C:/x/main.rua" { return 42; }
            return 2;
        }
    }
}"#,
    );

    let mut vm = Vm::new();
    rua::std::install(&mut vm);
    vm.set_script_path("C:/x/main.rua");
    let v = vm.call(&unit, "main::main").expect("the run should not fail");
    assert!(matches!(v, Value::Int(42)), "after attach it should be readable: {v:?}");

    let mut bare = Vm::new();
    rua::std::install(&mut bare);
    let v = bare.call(&unit, "main::main").expect("the run should not fail");
    assert!(matches!(v, Value::Int(1)), "without attach it gives None: {v:?}");
}

// ─────────────────────────────────────────── 嵌套匿名函数（捕获传递）

#[test]
fn nested_closure_captures_outer_param_and_capture() {
    let src = r#"
fn make(a: int) -> function(int) -> function(int) -> int {
    return |b: int| -> function(int) -> int {
        return |c: int| -> int { a + b + c };
    };
}

fn main() -> int {
    let mid = make(10);
    let inner = mid(20);
    return inner(3);
}
"#;
    assert_eq!(run_int(src), 33);
}

#[test]
fn nested_closure_siblings_each_get_own_env() {
    let src = r#"
fn main() -> int {
    let a = 4;
    let make_pair = |b: int| -> array<int> {
        let x = |c: int| -> int { a * 10 + b + c };
        let y = |c: int| -> int { a * 100 + b * 10 + c };
        return [x(1), y(2)];
    };
    let pair = make_pair(3);
    return pair[0] * 1000 + pair[1];
}
"#;
    // x(1)=4*10+3+1=44，y(2)=400+30+2=432 → 44432
    assert_eq!(run_int(src), 44432);
}

#[test]
fn nested_closure_three_levels_in_module_graph() {
    let src = r#"
fn main() -> int {
    let a = 1;
    let l1 = |b: int| -> function(int) -> function(int) -> int {
        return |c: int| -> function(int) -> int {
            return |d: int| -> int { a + b * 10 + c * 100 + d * 1000 };
        };
    };
    let l2 = l1(2);
    let l3 = l2(3);
    return l3(4);
}
"#;
    assert_eq!(run_graph_int(src), 4321);
}

// ─────────────────────────────────────────── 编译期常量 const

#[test]
fn const_scalar_and_pure_operators_are_inlined() {
    let src = r#"
const BASE: int = 40;
const ANSWER: int = BASE + 2 * 1;
const NEG: int = -5;
const RATIO: float = 3.0 / 2.0;
const FLAG: bool = (1 < 2) && !(3 == 4);
const WORD: string = "ru" + "a";
const NOTHING: None = None;

fn main() -> int {
    let x = ANSWER;
    let y = NEG + 7;
    let z = RATIO;
    let ok = FLAG && (WORD == "rua") && (NOTHING == None);
    if ok && z > 1.0 {
        return x + y;
    }
    return 0;
}
"#;
    assert_eq!(run_int(src), 44);
}

#[test]
fn const_can_reference_constants_declared_later() {
    let src = r#"
const A: int = B + 1;
const B: int = C * 2;
const C: int = 20;

fn main() -> int { A }
"#;
    assert_eq!(run_int(src), 41);
}

#[test]
fn const_is_usable_from_closures() {
    let src = r#"
const OFFSET: int = 40;

fn main() -> int {
    let add = |x: int| -> int { x + OFFSET };
    return add(2);
}
"#;
    assert_eq!(run_int(src), 42);
    assert_eq!(run_graph_int(src), 42);
}

#[test]
fn const_in_inline_mod_is_flattened_with_prefix() {
    let src = r#"
mod m {
    pub const K: int = 7;
}

fn main() -> int { m::K }
"#;
    assert_eq!(run_int(src), 7);
}

#[test]
fn local_variable_can_shadow_const() {
    let src = r#"
const X: int = 1;

fn main() -> int {
    let X: int = 2;
    return X;
}
"#;
    assert_eq!(run_int(src), 2);
}

#[test]
fn const_cycles_are_rejected() {
    let err = analyze_errors("const A: int = B;\nconst B: int = A;\nfn main() -> int { A }\n");
    assert!(err.contains("cyclic constant dependency"), "{err}");
}

#[test]
fn const_checked_arithmetic_errors_are_compile_time_errors() {
    let div = analyze_errors("const X: int = 1 / 0;\nfn main() -> int { X }\n");
    assert!(div.contains("division by zero"), "{div}");
    let over = analyze_errors(
        "const X: int = 9223372036854775807 + 1;\nfn main() -> int { X }\n",
    );
    assert!(over.contains("integer overflow"), "{over}");
}

#[test]
fn const_type_mismatch_is_reported() {
    let a = analyze_errors("const X: int = \"no\";\nfn main() -> int { 0 }\n");
    assert!(a.contains("declared as `int`") && a.contains("`string`"), "{a}");
    let b = analyze_errors("const X: int = 1.5;\nfn main() -> int { 0 }\n");
    assert!(b.contains("declared as `int`") && b.contains("`float`"), "{b}");
}

#[test]
fn const_initializer_rejects_runtime_constructs() {
    let call = analyze_errors("fn f() -> int { 1 }\nconst X: int = f();\nfn main() -> int { 0 }\n");
    assert!(call.contains("function call"), "{call}");
    let arr = analyze_errors("const X: array = [1, 2];\nfn main() -> int { 0 }\n");
    assert!(arr.contains("container literal"), "{arr}");
    let mut_ref = analyze_errors("let X = 1;\nfn main() -> int { 0 }\n");
    // 顶层 `let` 不是合法 item；常量只能引用常量，不引用变量。
    assert!(!mut_ref.is_empty());
    let call_var = analyze_errors("const X: int = Y;\nfn main() -> int { X }\n");
    assert!(call_var.contains("is not a constant"), "{call_var}");
}

#[test]
fn const_requires_explicit_type() {
    let err = analyze_errors("const X = 1;\nfn main() -> int { 0 }\n");
    assert!(err.contains("explicit type"), "{err}");
}

#[test]
fn const_duplicate_and_function_conflict_are_rejected() {
    let dup = analyze_errors("const X: int = 1;\nconst X: int = 2;\nfn main() -> int { X }\n");
    assert!(dup.contains("defined twice"), "{dup}");
    let clash = analyze_errors("fn X() -> int { 1 }\nconst X: int = 2;\nfn main() -> int { 0 }\n");
    assert!(clash.contains("value namespace"), "{clash}");
}

#[test]
fn const_works_in_match_patterns_and_nullable_declarations() {
    let src = r#"
const TWO: int = 2;
const NOTHING: int? = None;

fn main() -> int {
    match 2 {
        TWO => return match NOTHING {
            None => 42,
            _ => 0,
        },
        _ => return 0,
    }
}
"#;
    assert_eq!(run_int(src), 42);
}

#[test]
fn const_works_inside_string_interpolation() {
    let src = r#"
const WHO: string = "rua";

fn main() -> string {
    return "hi {WHO}!";
}
"#;
    let (vm, v) = run_src(src);
    assert_eq!(vm.display_value(&v), "hi rua!");
    let unit = graph_std_unit(src);
    let mut vm = Vm::new();
    rua::std::install(&mut vm);
    let v = vm.call(&unit, "main::main").expect("the run should not fail");
    assert_eq!(vm.display_value(&v), "hi rua!");
}
