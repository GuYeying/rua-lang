//! 字段读写的发射条件（字段访问第一层）。
//!
//! 第一层只做一件事：**静态类型确定的字段读 / 写，编成「类型 + 下标」**，
//! 运行期不再按名字做一次线性扫。它不改对象表示（`Object.fields` 还是
//! `Vec<Value>`），所以省下的只是那次扫描 + `SymbolId` 比较；真正的
//! 一条 `mov` 要等第二层（字段内联进对象、偏移固定）。
//!
//! 这里测的是"**该发的时候发了、发对了**"，不测快慢 —— 时间在
//! `bench/` 里量，测试里量时间只会假绿。
//!
//! 为什么不测"类型对不上"那条错误分支：它要求跑期对象与编译期 descriptor
//! 不一致，而编译器保证不会。要造得手工拼一个 `Unit`，测的是自己拼错，
//! 不是产品行为。这条校验的价值在于"真出这种镜像时不静默读错字段"。

use rua::core::MemoryLoader;
use rua::{Compiler, Instr, Op};

fn unit_of(src: &str) -> std::sync::Arc<rua::Unit> {
    let program = rua::analyze_source(src);
    assert!(
        program.is_clean(),
        "分析阶段不该有错：{:?}",
        program
            .diagnostics
            .iter()
            .map(|d| d.message.clone())
            .collect::<Vec<_>>()
    );
    Compiler::new(Box::new(MemoryLoader::new(Vec::new())))
        .compile(&program)
        .unwrap_or_else(|e| panic!("编译失败：{}", e.message))
}

/// 该函数体里所有 `LoadField`，收成 `(类型下标, 字段下标)`。
fn loads(unit: &rua::Unit, func: &str) -> Vec<(u32, u8)> {
    let f = unit
        .functions
        .iter()
        .find(|f| f.name == func)
        .unwrap_or_else(|| panic!("没有函数 `{func}`"));
    f.code
        .iter()
        .filter(|i| i.op == Op::LoadField)
        .map(|Instr { c, aux, .. }| (*aux, *c))
        .collect()
}

/// 该函数体里有没有任何动态字段读。
fn has_dyn(unit: &rua::Unit, func: &str) -> bool {
    unit.functions
        .iter()
        .find(|f| f.name == func)
        .unwrap_or_else(|| panic!("没有函数 `{func}`"))
        .code
        .iter()
        .any(|i| i.op == Op::GetFieldDyn)
}

/// 该函数体里所有 `StoreField`，同样收成 `(类型下标, 字段下标)`。
fn stores(unit: &rua::Unit, func: &str) -> Vec<(u32, u8)> {
    let f = unit
        .functions
        .iter()
        .find(|f| f.name == func)
        .unwrap_or_else(|| panic!("没有函数 `{func}`"));
    f.code
        .iter()
        .filter(|i| i.op == Op::StoreField)
        .map(|Instr { c, aux, .. }| (*aux, *c))
        .collect()
}

/// 该函数体里有没有任何动态字段写。
fn has_dyn_store(unit: &rua::Unit, func: &str) -> bool {
    unit.functions
        .iter()
        .find(|f| f.name == func)
        .unwrap_or_else(|| panic!("没有函数 `{func}`"))
        .code
        .iter()
        .any(|i| i.op == Op::SetFieldDyn)
}

/// 类型下标 → 类型名（断言里读起来是人话）。
fn type_name(unit: &rua::Unit, ti: u32) -> &'static str {
    let d = unit
        .types
        .get(ti as usize)
        .unwrap_or_else(|| panic!("类型下标 {ti} 越界"));
    unit.symbol(d.name)
}

const P_SRC: &str = "\
struct P {
    x: int,
    y: float,
}

fn read_x(p: P) -> int {
    p.x
}

fn read_y(p: P) -> float {
    p.y
}

fn main() -> int {
    read_x(P { x: 7, y: 1.5 })
}
";

#[test]
fn static_receiver_emits_load_field() {
    let unit = unit_of(P_SRC);
    let got = loads(&unit, "read_x");
    assert_eq!(got.len(), 1, "`p.x` 应当且只应当发一条 LoadField：{got:?}");
    let (ti, c) = got[0];
    assert_eq!(type_name(&unit, ti), "P", "类型下标应当指向 P");
    assert_eq!(c, 0, "x 是第一个字段");
    assert!(!has_dyn(&unit, "read_x"), "不应再有按名字查的 GetFieldDyn");
}

#[test]
fn field_index_follows_declaration_order() {
    let unit = unit_of(P_SRC);
    let got = loads(&unit, "read_y");
    assert_eq!(got.len(), 1, "`p.y` 应当发一条 LoadField：{got:?}");
    let (ti, c) = got[0];
    assert_eq!(type_name(&unit, ti), "P");
    assert_eq!(c, 1, "y 是第二个字段，下标必须按声明顺序");
}

/// 两个结构体都有叫 `x` 的字段但位置不同。这条是第二层之前最重要的
/// 正确性护栏：下标是**按接收者的类型**算的，不是按名字查出来的。
#[test]
fn same_field_name_different_types_get_different_index() {
    let unit = unit_of(
        "\
struct A {
    x: int,
    pad: int,
}

struct B {
    pad: int,
    x: int,
}

fn from_a(a: A) -> int {
    a.x
}

fn from_b(b: B) -> int {
    b.x
}

fn main() -> int {
    from_a(A { x: 1, pad: 0 }) + from_b(B { x: 2, pad: 0 })
}
",
    );
    let (ta, ca) = loads(&unit, "from_a")[0];
    let (tb, cb) = loads(&unit, "from_b")[0];
    assert_eq!(type_name(&unit, ta), "A");
    assert_eq!(type_name(&unit, tb), "B");
    assert_eq!(ca, 0, "A.x 是第一个");
    assert_eq!(cb, 1, "B.x 是第二个 —— 同名不同位，必须各自算对");
}

/// `p.x += 1` 的**读**那一半也走静态下标（写那一半仍是 `SetFieldDyn`）。
#[test]
fn compound_assign_still_emits_load_field() {
    let unit = unit_of(
        "\
struct P {
    x: int,
}

fn bump(p: P) {
    p.x += 1;
}

fn main() -> int {
    0
}
",
    );
    let got = loads(&unit, "bump");
    assert_eq!(got.len(), 1, "`p.x += 1` 的读应当发一条 LoadField：{got:?}");
    assert_eq!(got[0].1, 0);
}

/// 静态接收者上的写也走下标。
#[test]
fn static_receiver_emits_store_field() {
    let unit = unit_of(
        "\
struct P {
    x: int,
    y: int,
}

fn set_x(p: P) {
    p.x = 7;
}

fn main() -> int {
    set_x(P { x: 0, y: 0 });
    0
}
",
    );
    let got = stores(&unit, "set_x");
    assert_eq!(got.len(), 1, "`p.x = 7` 应当发一条 StoreField：{got:?}");
    let (ti, c) = got[0];
    assert_eq!(type_name(&unit, ti), "P");
    assert_eq!(c, 0);
    assert!(!has_dyn_store(&unit, "set_x"), "不应再有按名字写的 SetFieldDyn");
}

/// `p.x += 1` 两半都是静态的：读一条 `LoadField`、写一条 `StoreField`。
#[test]
fn compound_assign_emits_both_static_halves() {
    let unit = unit_of(
        "\
struct P {
    x: int,
    y: int,
}

fn bump(p: P) {
    p.y += 1;
}

fn main() -> int {
    0
}
",
    );
    assert_eq!(stores(&unit, "bump").len(), 1, "写的那一半要发 StoreField");
    assert_eq!(loads(&unit, "bump").len(), 1, "读的那一半要发 LoadField");
    assert_eq!(stores(&unit, "bump")[0].1, 1, "y 是第二个字段");
    assert_eq!(loads(&unit, "bump")[0].1, 1);
    assert!(!has_dyn_store(&unit, "bump"));
}

/// 同名不同位的两个类型，写的时候下标各算各的。
#[test]
fn write_index_follows_receiver_type() {
    let unit = unit_of(
        "\
struct A {
    x: int,
    pad: int,
}

struct B {
    pad: int,
    x: int,
}

fn put_a(a: A) {
    a.x = 1;
}

fn put_b(b: B) {
    b.x = 2;
}

fn main() -> int {
    0
}
",
    );
    let (ta, ca) = stores(&unit, "put_a")[0];
    let (tb, cb) = stores(&unit, "put_b")[0];
    assert_eq!(type_name(&unit, ta), "A");
    assert_eq!(type_name(&unit, tb), "B");
    assert_eq!(ca, 0, "A.x 是第一个");
    assert_eq!(cb, 1, "B.x 是第二个 —— 写错这里会安静地改坏 pad");
}

/// 写进去的值要真的落在字段上。
#[test]
fn writes_are_still_right() {
    let unit = unit_of(
        "\
struct P {
    x: int,
    y: int,
}

fn set(p: P) -> int {
    p.x = 3;
    p.y = 4;
    p.x * 10 + p.y
}

fn main() -> int {
    set(P { x: 0, y: 0 })
}
",
    );
    let mut vm = rua::Vm::new();
    match vm.call(&unit, "main").expect("运行时不报错") {
        rua::Value::Int(v) => assert_eq!(v, 3 * 10 + 4),
        other => panic!("期望 int，实际 {other:?}"),
    }
    assert_eq!(stores(&unit, "set").len(), 2, "两次写各一条 StoreField");
}

/// 值是对的 —— 语义层面的门槛。发射断言立住了但值错了，等于换了个更快的错。
#[test]
fn values_are_still_right() {
    let unit = unit_of(
        "\
struct P {
    x: int,
    y: int,
}

fn dot(p: P) -> int {
    p.x * 3 + p.y * 4
}

fn main() -> int {
    dot(P { x: 5, y: 7 })
}
",
    );
    let mut vm = rua::Vm::new();
    match vm.call(&unit, "main").expect("运行时不报错") {
        rua::Value::Int(v) => assert_eq!(v, 5 * 3 + 7 * 4),
        other => panic!("期望 int，实际 {other:?}"),
    }
    assert_eq!(loads(&unit, "dot").len(), 2, "两个字段读各一条");
}
