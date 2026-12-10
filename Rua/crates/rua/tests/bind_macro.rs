//! 绑定宏原型：`#[rua::interface]` + `#[rua::func]` + `RuaObj` 桥。
//!
//! 这一组测的是"Rust 侧的 trait 约束被一颗脚本对象满足"：
//! `process<C: Codec>` 在 Rust 里是泛型，实例化成 `C = RuaObj`；
//! `RuaObj: Codec` 由 `#[rua::interface]` 生成，方法体重入解释器，
//! 按对象 descriptor 找到脚本的 `impl Codec for Point`。
//!
//! 三条断言各守一层：分析期类型串认得 `dyn Trait`、运行期真的调到脚本方法、
//! 没实现 trait 的对象在分析期就被拦。

#![allow(dead_code)]

use std::sync::Arc;

use rua::core::MemoryLoader;
use rua::Compiler;

/// 文件模块（`tests/bind_macro/helper.rs`）。`tests/*.rs` 都是独立的 crate root，
/// 子模块得显式给路径。
#[path = "bind_macro/helper.rs"]
mod helper;

// ---------------------------------------------------------------------------
// 被导出的 Rust 侧
// ---------------------------------------------------------------------------

#[rua::interface]
trait Codec {
    fn encode(&self, data: &str) -> String;
}

#[rua::func]
fn process<C: Codec>(codec: C, data: &str) -> String {
    format!("[{}]", codec.encode(data))
}

/// `&mut self`：脚本对象的字段本来就是共享可变，Rust 侧的 `&mut` 只是独占承诺。
#[rua::interface]
trait Bump {
    fn bump(&mut self, by: i64);
    fn value(&self) -> i64;
}

#[rua::func]
fn bump_twice(mut c: impl Bump, by: i64) -> i64 {
    c.bump(by);
    c.bump(by);
    c.value()
}

/// `Result` 落到脚本侧是真 `Result` 值，不是 panic。
#[rua::func]
fn divide(a: i64, b: i64) -> Result<i64, String> {
    if b == 0 {
        Err("division by zero".to_string())
    } else {
        Ok(a / b)
    }
}

/// Rust 类型 ↔ 脚本 `struct`：值语义，字段拷贝。
#[rua::ty]
struct Point {
    x: i64,
    y: i64,
    tag: String,
}

#[rua::func]
fn midpoint(a: Point, b: Point) -> Point {
    Point {
        x: (a.x + b.x) / 2,
        y: (a.y + b.y) / 2,
        tag: format!("{}|{}", a.tag, b.tag),
    }
}

/// 宿主侧的**关联函数**：`name = "Point::origin"` 让脚本写 `Point::origin()`。
///
/// 关联函数在 Rua 里就是普通函数（`Op::Call` 直调），只是名字带类型前缀；
/// 宿主把名字声明成完整路径，编译期就能命中 —— 前提是不加 `__host_` 前缀。
#[rua::func(name = "Point::origin")]
fn point_origin() -> Point {
    Point {
        x: 5,
        y: 6,
        tag: "o".to_string(),
    }
}

/// trait object 形参的三种写法：脚本侧都是 `dyn Shape`，宿主侧只是换个壳。
#[rua::interface]
pub trait Shape {
    fn area(&self) -> i64;
}

#[rua::func]
fn area_of_impl(s: impl Shape) -> i64 {
    s.area()
}

#[rua::func]
fn area_of_box(s: Box<dyn Shape>) -> i64 {
    s.area()
}

#[rua::func]
fn area_of_ref(s: &dyn Shape) -> i64 {
    s.area()
}

/// 带默认方法的 interface：`hello` 的实现在 Rust 侧，不进脚本契约。
#[rua::interface]
pub trait Greet {
    fn name(&self) -> String;
    fn hello(&self) -> String {
        format!("hi {}", self.name())
    }
}

#[rua::func]
fn greet_hello(g: impl Greet) -> String {
    // 走 trait 默认体；默认体里再回调脚本实现的 `name`
    g.hello()
}

/// 超 trait：`impl Sized2 for X` 也要求 `impl Named for X`。
#[rua::interface]
pub trait Named {
    fn label(&self) -> String;
}

#[rua::interface]
pub trait Sized2: Named {
    fn size(&self) -> i64;
}

/// `#[rua::impls]` 的 `&mut self`：改的是**拷贝**，不回写脚本对象。
#[rua::ty]
struct Counter {
    n: i64,
}

#[rua::impls]
impl Counter {
    fn bump(&mut self, by: i64) -> i64 {
        self.n += by;
        self.n
    }
}

// ---------------------------------------------------------------------------
// module：一次 declare / 一次 install
// ---------------------------------------------------------------------------

#[rua::module(name = "demo")]
mod demo {
    #[rua::func]
    pub fn twice(x: i64) -> i64 {
        x * 2
    }

    #[rua::func]
    pub fn name_len(s: &str) -> i64 {
        s.chars().count() as i64
    }

    #[rua::ty]
    pub struct Vec2 {
        pub x: f64,
        pub y: f64,
    }

    #[rua::impls]
    impl Vec2 {
        // 无 `self`：关联函数，脚本名 `Vec2::new`，进宿主函数表而不是方法表。
        pub fn new(x: f64, y: f64) -> Vec2 {
            Vec2 { x, y }
        }

        pub fn scaled(&self, k: f64) -> Vec2 {
            Vec2 {
                x: self.x * k,
                y: self.y * k,
            }
        }
    }

    // 内建类型上的**未登记**方法名：`bitlen` 不在 `BUILTIN_METHODS` 白名单里，
    // 完全靠宏的声明 + 清单让它可用。
    #[rua::func(method = "int.bitlen")]
    pub fn bit_len(x: i64) -> i64 {
        64 - x.leading_zeros() as i64
    }

    // 脚本对象实现的能力：由 `#[rua::interface]` 声明形状，`RuaObj: Sink` 接住。
    // `#[rua::module]` 要把这份声明一起聚合，脚本那边的 `impl Sink for Bucket`
    // 才不会被判"没有声明这个方法"。
    #[rua::interface]
    pub trait Sink {
        fn push(&mut self, item: i64);
    }

    /// 接收者是 `RuaObj`：每次 `push` 都重入解释器，调脚本自己的 `impl`。
    #[rua::func]
    pub fn drain(mut sink: impl Sink, n: i64) -> i64 {
        for i in 0..n {
            sink.push(i);
        }
        n
    }
}

// ---------------------------------------------------------------------------
// 跑一遍脚本
// ---------------------------------------------------------------------------

const SCRIPT: &str = r#"
trait Codec { fn encode(self, data: string) -> string }

struct Point { x: int }

impl Codec for Point {
    fn encode(self, data: string) -> string {
        return "{self.x}:{data}";
    }
}

fn main() -> string {
    let p = Point { x: 7 };
    return __host_process(p, "hi");
}
"#;

/// 分析 + 编译。有诊断就返回 `None`（调用方自己断言）。
fn build(src: &str) -> (Option<Arc<rua::Unit>>, Vec<String>) {
    build_with(src, __RUA_DECL_PROCESS)
}

fn build_with(
    src: &str,
    decl: (&'static str, &'static [&'static str], Option<&'static str>),
) -> (Option<Arc<rua::Unit>>, Vec<String>) {
    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = rua::ExternalSymbols::default();
    rua::std::declare(&mut ext);
    // 宏生成的声明：`(宿主名, 参数类型串, 返回类型串)`。
    let (name, params, ret) = decl;
    ext.declare_host_fn_full(name, params, ret);
    let graph = rua::load_module_graph_with("main", &loader, &ext);
    let diags: Vec<String> = graph
        .modules
        .iter()
        .flat_map(|m| m.diagnostics.iter().map(|d| d.message.clone()))
        .collect();
    if !diags.is_empty() {
        return (None, diags);
    }
    let mut cc = Compiler::new(Box::new(loader));
    for h in rua::std::hosts() {
        cc = cc.with_host(h.name, h.params.len());
    }
    cc = cc.with_host(name, params.len());
    let unit = cc
        .compile_graph(&graph)
        .unwrap_or_else(|e| panic!("compilation failed: {}", e.message));
    (Some(unit), Vec::new())
}

#[test]
fn interface_registers_the_trait_shape() {
    // 分析器拿到的形状必须就是 Rust 签名的那一份：接收者占第一个参数位。
    let mut ext = rua::ExternalSymbols::default();
    __rua_interface_Codec(&mut ext);

    let info = ext.traits.get("Codec").expect("the trait should be in the table");
    assert_eq!(info.methods.len(), 1, "{:?}", info.methods);
    let m = &info.methods[0];
    assert_eq!(m.name, "encode");
    assert!(m.has_self, "the first parameter is self");
    assert_eq!(m.arity, 1, "only the explicit parameter data");
    assert!(ext.prelude.contains("Codec"), "a host trait needs no use");
}

#[test]
fn rust_generic_over_script_object_calls_back_into_the_interpreter() {
    let (unit, diags) = build(SCRIPT);
    assert!(diags.is_empty(), "the analysis pass should report nothing: {diags:?}");
    let unit = unit.expect("the compiled artifact should be present");

    let mut vm = rua::Vm::new();
    rua::std::install(&mut vm);
    __rua_install_process(&mut vm);
    vm.attach_unit(Arc::clone(&unit));

    let v = vm.call(&unit, "main::main").expect("the run should not fail");
    assert_eq!(
        vm.display_value(&v),
        "[7:hi]",
        "the bridge did not reach the script `impl Codec for Point`"
    );
}

#[test]
fn an_object_that_does_not_implement_the_trait_is_rejected_at_analysis() {
    let src = r#"
trait Codec { fn encode(self, data: string) -> string }

struct Other { y: int }

fn main() -> string {
    let o = Other { y: 1 };
    return __host_process(o, "hi");
}
"#;
    let (_, diags) = build(src);
    assert!(!diags.is_empty(), "an object that does not implement Codec must not pass analysis: {diags:?}");
}

#[test]
fn a_non_object_argument_is_rejected_at_runtime() {
    // 脚本用 `any` 绕过静态检查时，桥自己得拦（`RuaObj::new` 不收非对象）。
    let src = r#"
trait Codec { fn encode(self, data: string) -> string }

fn main() -> string {
    let x: any = 3;
    return __host_process(x, "hi");
}
"#;
    let (unit, _) = build(src);
    let unit = unit.expect("the compiled artifact should be present");
    let mut vm = rua::Vm::new();
    rua::std::install(&mut vm);
    __rua_install_process(&mut vm);
    vm.attach_unit(Arc::clone(&unit));
    let err = vm.call(&unit, "main::main").unwrap_err();
    assert!(
        err.message.contains("must be an object"),
        "the error should say it is not an object: {}",
        err.message
    );
}

#[test]
fn result_returns_become_a_real_result_value() {
    let ok_src = r#"
fn main() -> string {
    return match __host_divide(10, 2) {
        Ok(v) => "ok:" + to_string(v),
        Err(e) => "err:" + to_string(e),
    };
}
"#;
    let (unit, diags) = build_with(ok_src, __RUA_DECL_DIVIDE);
    assert!(diags.is_empty(), "the analysis pass should report nothing: {diags:?}");
    let unit = unit.expect("the compiled artifact should be present");
    let mut vm = rua::Vm::new();
    rua::std::install(&mut vm);
    __rua_install_divide(&mut vm);
    vm.attach_unit(Arc::clone(&unit));
    let v = vm.call(&unit, "main::main").expect("the run should not fail");
    assert_eq!(vm.display_value(&v), "ok:5");

    let err_src = r#"
fn main() -> string {
    return match __host_divide(1, 0) {
        Ok(v) => "ok:" + to_string(v),
        Err(e) => "err:" + to_string(e),
    };
}
"#;
    let (unit, diags) = build_with(err_src, __RUA_DECL_DIVIDE);
    assert!(diags.is_empty(), "the analysis pass should report nothing: {diags:?}");
    let unit = unit.expect("the compiled artifact should be present");
    let mut vm = rua::Vm::new();
    rua::std::install(&mut vm);
    __rua_install_divide(&mut vm);
    vm.attach_unit(Arc::clone(&unit));
    let v = vm.call(&unit, "main::main").expect("`Err` must not crash the process");
    assert_eq!(vm.display_value(&v), "err:division by zero");
}

#[test]
fn rust_type_crosses_into_the_script_as_a_struct() {
    let src = r#"
struct Point { x: int, y: int, tag: string }

fn main() -> string {
    let a = Point { x: 0, y: 0, tag: "a" };
    let b = Point { x: 10, y: 8, tag: "b" };
    let m = __host_midpoint(a, b);
    return "{m.x},{m.y},{m.tag}";
}
"#;
    let (unit, diags) = build_with(src, __RUA_DECL_MIDPOINT);
    assert!(diags.is_empty(), "the analysis pass should report nothing: {diags:?}");
    let unit = unit.expect("the compiled artifact should be present");

    let mut vm = rua::Vm::new();
    rua::std::install(&mut vm);
    __rua_install_midpoint(&mut vm);
    vm.attach_unit(Arc::clone(&unit));

    let v = vm.call(&unit, "main::main").expect("the run should not fail");
    // 字段真的过去了、也真的回来了：`x`/`y` 是算出来的，`tag` 是拼出来的。
    assert_eq!(vm.display_value(&v), "5,4,a|b");
}

#[test]
fn ty_registers_the_struct_shape() {
    // 分析器拿到的字段类型串必须就是 `RuaTy` 映射后的那一份。
    let mut ext = rua::ExternalSymbols::default();
    __rua_ty_Point(&mut ext);

    assert!(ext.structs.contains_key("Point"), "the struct should be in the table");
    let fields = ext.fields.get("Point").expect("the field table should be in the table");
    let names: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, ["x", "y", "tag"], "{:?}", fields);
}

#[test]
fn module_macro_aggregates_declare_and_install() {
    let src = r#"
mod demo { struct Vec2 { x: float, y: float } }

trait Sink { fn push(self, item: int) }

struct Bucket { total: int }
impl Sink for Bucket {
    fn push(self, item: int) { self.total = self.total + item; }
}

fn main() -> int {
    let v = demo::Vec2 { x: 3.0, y: 4.0 };
    let w = v.scaled(2.0);
    let z = demo::Vec2::new(2.0, 9.0);   // impls 里的关联函数
    let n = 5;
    let b = Bucket { total: 0 };
    demo::drain(b, 4);        // 0 + 1 + 2 + 3，写回 b.total
    return demo::twice(21) + demo::name_len("rua!") + w.x.to_int() + n.bitlen() + b.total + z.x.to_int();
}
"#;
    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = rua::ExternalSymbols::default();
    rua::std::declare(&mut ext);
    // 一条语句代替逐函数的 `declare_host_fn_full`。
    __rua_demo_declare(&mut ext);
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
    cc = cc
        // 名字从宏声明的常量里取，不手抄 —— `#[rua::module]` 会把 `mod` 路径
        // 写进成员的声明名（`demo::twice`），手抄一份必然对不上
        .with_hosts(__RUA_HOSTS_DEMO)
        // 模块里 `#[rua::impls]` 与 `method = "…"` 的清单，同一条语句吃进去
        .with_type_methods(__RUA_METHODS_DEMO);
    let unit = cc.compile_graph(&graph).expect("compilation should not fail");

    let mut vm = rua::Vm::new();
    rua::std::install(&mut vm);
    // 一条语句代替逐函数的 `__rua_install_*`。
    __rua_demo_install(&mut vm);
    vm.attach_unit(Arc::clone(&unit));
    let v = vm.call(&unit, "main::main").expect("the run should not fail");
    // 42 + 4 + 6(=3.0*2) + 3(=bitlen(5)) + 6(=0+1+2+3) + 2(=new 的 x)
    assert_eq!(vm.display_value(&v), "63");
}

#[test]
fn module_manifest_lists_every_method() {
    // 顺序 = 源码里出现的顺序。`Vec2` 的 `#[rua::impls]` 在 `bit_len` 之前。
    // 类型名带模块前缀（`demo::Vec2`），和脚本侧 `mod demo { struct Vec2 }` 对齐。
    // `Vec2::new` 没有 `self`，不在方法表里 —— 混进来会让编译器以为
    // `Vec2` 有方法 `new`，`v.new(..)` 这种调用会判成合法。
    assert_eq!(
        __RUA_METHODS_DEMO,
        [("demo::Vec2", "scaled"), ("int", "bitlen")].as_slice()
    );
}

#[test]
fn module_manifest_lists_host_functions_and_assoc() {
    assert_eq!(
        __RUA_HOSTS_DEMO,
        [
            ("demo::twice", 1),
            ("demo::name_len", 1),
            ("demo::Vec2::new", 2),
            ("demo::drain", 2),
        ]
        .as_slice()
    );
}

#[test]
fn mut_self_methods_mutate_the_script_object() {
    let src = r#"
trait Bump {
    fn bump(self, by: int)
    fn value(self) -> int
}

struct Counter { n: int }

impl Bump for Counter {
    fn bump(self, by: int) { self.n = self.n + by; }
    fn value(self) -> int { self.n }
}

fn main() -> int {
    let c = Counter { n: 0 };
    let r = __host_bump_twice(c, 2);
    return c.n * 100 + r;
}
"#;
    let (unit, diags) = build_with(src, __RUA_DECL_BUMP_TWICE);
    assert!(diags.is_empty(), "the analysis pass should report nothing: {diags:?}");
    let unit = unit.expect("the compiled artifact should be present");

    let mut vm = rua::Vm::new();
    rua::std::install(&mut vm);
    __rua_install_bump_twice(&mut vm);
    vm.attach_unit(Arc::clone(&unit));

    let v = vm.call(&unit, "main::main").expect("the run should not fail");
    // `c.n` 从脚本侧读也是 4：`&mut self` 真的改到了同一个对象。
    assert_eq!(vm.display_value(&v), "404", "`&mut self` did not reach the script object");
}

// ---------------------------------------------------------------------------
// `#[rua::impls]`：impl 块里的方法 → 脚本侧的 `Point.norm`
// ---------------------------------------------------------------------------

#[rua::ty]
struct Vec2 {
    x: f64,
    y: f64,
}

#[rua::impls]
impl Vec2 {
    fn scaled(&self, k: f64) -> Vec2 {
        Vec2 {
            x: self.x * k,
            y: self.y * k,
        }
    }

    fn sum_i(&self) -> i64 {
        self.x as i64 + self.y as i64
    }
}

#[test]
fn impls_infers_the_type_from_the_impl_block() {
    let src = r#"
struct Vec2 { x: float, y: float }

fn main() -> int {
    let v = Vec2 { x: 3.0, y: 4.0 };
    let w = v.scaled(2.0);
    return w.sum_i();
}
"#;
    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = rua::ExternalSymbols::default();
    rua::std::declare(&mut ext);
    __rua_ty_Vec2(&mut ext);
    __rua_methods_Vec2_declare(&mut ext);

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
    // 宿主方法要告诉编译器：静态类型 Vec2 上找不到 descriptor 不算错。
    // 清单由 `#[rua::impls]` 生成，不用手抄方法名。
    assert_eq!(
        __RUA_METHODS_VEC2,
        [("Vec2", "scaled"), ("Vec2", "sum_i")].as_slice()
    );
    cc = cc.with_type_methods(__RUA_METHODS_VEC2);
    let unit = cc.compile_graph(&graph).expect("compilation should not fail");

    let mut vm = rua::Vm::new();
    rua::std::install(&mut vm);
    __rua_methods_Vec2(&mut vm);
    vm.attach_unit(Arc::clone(&unit));

    let v = vm.call(&unit, "main::main").expect("the run should not fail");
    // w = (6, 8) → 6 + 8
    assert_eq!(vm.display_value(&v), "14");
}

#[test]
fn impls_mut_self_changes_a_copy_not_the_script_object() {
    let src = r#"
struct Counter { n: int }

fn main() -> int {
    let c = Counter { n: 10 };
    let r = c.bump(5);
    // r 是拷贝改完的值（15）；c.n 仍是 10 —— 值语义，不回写
    return r * 100 + c.n;
}
"#;
    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = rua::ExternalSymbols::default();
    rua::std::declare(&mut ext);
    __rua_ty_Counter(&mut ext);
    __rua_methods_Counter_declare(&mut ext);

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
    assert_eq!(__RUA_METHODS_COUNTER, [("Counter", "bump")].as_slice());
    cc = cc.with_type_methods(__RUA_METHODS_COUNTER);
    let unit = cc.compile_graph(&graph).expect("compilation should not fail");

    let mut vm = rua::Vm::new();
    rua::std::install(&mut vm);
    __rua_methods_Counter(&mut vm);
    vm.attach_unit(Arc::clone(&unit));

    let v = vm.call(&unit, "main::main").expect("the run should not fail");
    assert_eq!(vm.display_value(&v), "1510");
}

// ---------------------------------------------------------------------------
// 宿主关联函数：`Vec2::new(..)` 这种写法（不是 `Vec2.new(..)`）
// ---------------------------------------------------------------------------

#[test]
fn assoc_function_on_a_host_type() {
    let src = r#"
struct Point { x: int, y: int, tag: string }

fn main() -> int {
    let p = Point::origin();
    return p.x + p.y + 1;
}
"#;
    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = rua::ExternalSymbols::default();
    rua::std::declare(&mut ext);
    __rua_ty_Point(&mut ext);
    let (n, p, r) = __RUA_DECL_POINT_ORIGIN;
    // 脚本可见名就是完整路径，没有 `__host_` 前缀
    assert_eq!(n, "Point::origin");
    ext.declare_host_fn_full(n, p, r);
    ext.assume_complete = true;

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
    cc = cc.with_host(n, p.len());
    let unit = cc.compile_graph(&graph).expect("compilation should not fail");

    let mut vm = rua::Vm::new();
    rua::std::install(&mut vm);
    __rua_install_point_origin(&mut vm);
    vm.attach_unit(Arc::clone(&unit));

    let v = vm.call(&unit, "main::main").expect("the run should not fail");
    assert_eq!(vm.display_value(&v), "12");
}

// ---------------------------------------------------------------------------
// `#[rua::func(method = "int.abs")]`：内建类型没有 Rust 类型可挂
// ---------------------------------------------------------------------------

#[rua::func(method = "int.abs")]
fn int_magnitude(x: i64) -> i64 {
    x.abs()
}

#[test]
fn method_option_hangs_on_a_builtin_type() {
    let src = r#"
fn main() -> int {
    let n = 0 - 7;
    return n.abs();
}
"#;
    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = rua::ExternalSymbols::default();
    let (n, p, r) = __RUA_DECL_INT_MAGNITUDE;
    ext.declare_host_fn_full(n, p, r);
    let (ty, name, params, ret) = __RUA_METHOD_INT_MAGNITUDE.expect("the method form should carry a method declaration");
    ext.declare_builtin_method(ty, name, params, ret);

    let graph = rua::load_module_graph_with("main", &loader, &ext);
    let diags: Vec<String> = graph
        .modules
        .iter()
        .flat_map(|m| m.diagnostics.iter().map(|d| d.message.clone()))
        .collect();
    assert!(diags.is_empty(), "the analysis pass should report nothing: {diags:?}");

    let mut cc = Compiler::new(Box::new(loader));
    cc = cc.with_host(n, p.len());
    assert_eq!(__RUA_METHODS_INT_MAGNITUDE, [("int", "abs")].as_slice());
    cc = cc.with_type_methods(__RUA_METHODS_INT_MAGNITUDE);
    let unit = cc.compile_graph(&graph).expect("compilation should not fail");

    let mut vm = rua::Vm::new();
    __rua_install_int_magnitude(&mut vm);
    vm.attach_unit(Arc::clone(&unit));

    let v = vm.call(&unit, "main::main").expect("the run should not fail");
    assert_eq!(vm.display_value(&v), "7");
}

// ---------------------------------------------------------------------------
// 文件模块：`mod helper;` 里自己包一层内联 `mod`
// ---------------------------------------------------------------------------

#[test]
fn a_file_module_wraps_its_own_inline_mod() {
    let src = r#"
fn main() -> int {
    return hlp::triple(4);
}
"#;
    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = rua::ExternalSymbols::default();
    rua::std::declare(&mut ext);
    helper::__rua_hlp_declare(&mut ext);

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
    cc = cc
        .with_host(
            helper::hlp::__RUA_DECL_TRIPLE.0,
            helper::hlp::__RUA_DECL_TRIPLE.1.len(),
        )
        .with_type_methods(helper::__RUA_METHODS_HLP);
    // 这一组没有类型方法，清单是空的 —— 形状统一，宿主不用分情况判断
    assert!(helper::__RUA_METHODS_HLP.is_empty());
    let unit = cc.compile_graph(&graph).expect("compilation should not fail");

    let mut vm = rua::Vm::new();
    rua::std::install(&mut vm);
    helper::__rua_hlp_install(&mut vm);
    vm.attach_unit(Arc::clone(&unit));

    let v = vm.call(&unit, "main::main").expect("the run should not fail");
    assert_eq!(vm.display_value(&v), "12");
}

// ---------------------------------------------------------------------------
// 反面：脚本不能自己 `impl` 内建类型 —— 那是宏的领地
// ---------------------------------------------------------------------------

#[test]
fn script_cannot_impl_a_builtin_type() {
    // 这条曾经是**假通过**：`rua check` 说没事，`rua run` 报"没有方法"。
    // 内建类型没有 descriptor，脚本里的 `impl` 根本挂不上去，只能由宿主宏挂。
    let src = r#"
impl int {
    fn double(self) -> int {
        return self + self;
    }
}

fn main() -> int {
    return 3.double();
}
"#;
    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = rua::ExternalSymbols::default();
    rua::std::declare(&mut ext);
    ext.assume_complete = true;

    let graph = rua::load_module_graph_with("main", &loader, &ext);
    let diags: Vec<String> = graph
        .modules
        .iter()
        .flat_map(|m| m.diagnostics.iter().map(|d| d.message.clone()))
        .collect();
    assert!(
        diags
            .iter()
            .any(|m| m.contains("is a builtin type, so scripts cannot `impl` it")),
        "should be caught while collecting: {diags:?}"
    );
    // 方法体不该再级联出"`self + self` 推不出类型"（第 3 行）—— 那句会把
    // 读者引向 `as int` 这种没用处的修法。
    let in_body = graph
        .modules
        .iter()
        .flat_map(|m| m.diagnostics.iter())
        .any(|d| d.span.line == 3);
    assert!(!in_body, "no extra diagnostics inside the body: {diags:?}");
}

// ---------------------------------------------------------------------------
// `#[rua::ty] enum`：三种变体形态，双向
// ---------------------------------------------------------------------------

#[rua::ty]
pub enum Shape2 {
    Empty,
    Rect(i64, i64),
    Labeled { text: String },
}

#[rua::func]
fn shape_empty() -> Shape2 {
    Shape2::Empty
}

#[rua::func]
fn shape_rect(w: i64, h: i64) -> Shape2 {
    Shape2::Rect(w, h)
}

#[rua::func]
fn shape_labeled(t: String) -> Shape2 {
    Shape2::Labeled { text: t }
}

/// 脚本 → 宿主：`from_value` 把三种形态都解一遍
#[rua::func]
fn shape_area(s: Shape2) -> i64 {
    match s {
        Shape2::Empty => -1,
        Shape2::Rect(w, h) => w * h,
        Shape2::Labeled { text } => text.len() as i64,
    }
}

#[test]
fn ty_enum_crosses_both_ways() {
    let src = r#"
enum Shape2 { Empty, Rect(int, int), Labeled { text: string } }

fn main() -> int {
    let a = __host_shape_empty();
    let b = __host_shape_rect(3, 4);
    let c = __host_shape_labeled("abcd");

    // 宿主 → 脚本：tag 按声明顺序 0/1/2，载荷落在 $0/$1 和具名字段上
    let ta = reflect::get(a, "$tag") as int;
    let tb = reflect::get(b, "$tag") as int;
    let tc = reflect::get(c, "$tag") as int;
    let area = (reflect::get(b, "$0") as int) * (reflect::get(b, "$1") as int);
    let len = reflect::get(c, "text");

    // 脚本 → 宿主：三个变体各解一次
    let e = __host_shape_area(Shape2::Empty);
    let r = __host_shape_area(Shape2::Rect(5, 6));
    let l = __host_shape_area(Shape2::Labeled { text: "xy" });

    return ta + tb * 10 + tc * 100 + area * 1000 + e + r * 10 + l * 1000;
}
"#;
    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = rua::ExternalSymbols::default();
    rua::std::declare(&mut ext);
    __rua_ty_Shape2(&mut ext);
    // 形状进了表，脚本才能构造和 match
    let info = ext.enums.get("Shape2").expect("the enum should be in the table");
    assert_eq!(info.variants.len(), 3);
    assert_eq!(info.variants[0].name, "Empty");
    assert_eq!(info.variants[1].tag, 1);
    let decls = [
        __RUA_DECL_SHAPE_EMPTY,
        __RUA_DECL_SHAPE_RECT,
        __RUA_DECL_SHAPE_LABELED,
        __RUA_DECL_SHAPE_AREA,
    ];
    for d in decls {
        ext.declare_host_fn_full(d.0, d.1, d.2);
    }
    ext.assume_complete = true;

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
    for d in decls {
        cc = cc.with_host(d.0, d.1.len());
    }
    let unit = cc.compile_graph(&graph).expect("compilation should not fail");

    let mut vm = rua::Vm::new();
    rua::std::install(&mut vm);
    __rua_install_shape_empty(&mut vm);
    __rua_install_shape_rect(&mut vm);
    __rua_install_shape_labeled(&mut vm);
    __rua_install_shape_area(&mut vm);
    vm.attach_unit(Arc::clone(&unit));

    // 0 + 10 + 200 + 12000 + (-1) + 300 + 2000 = 14509
    let v = vm.call(&unit, "main::main").expect("the run should not fail");
    assert_eq!(vm.display_value(&v), "14509");
}

// ---------------------------------------------------------------------------
// 超 trait：只做静态检查，运行期不查
// ---------------------------------------------------------------------------

#[test]
fn a_supertrait_must_be_implemented_too() {
    let src = r#"
struct S { n: int }

impl Sized2 for S {
    fn size(self) -> int { return self.n; }
}

fn main() -> int { return 0; }
"#;
    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = rua::ExternalSymbols::default();
    rua::std::declare(&mut ext);
    __rua_interface_Named(&mut ext);
    __rua_interface_Sized2(&mut ext);
    // 形状里带着 supers，脚本侧才查得到
    assert_eq!(ext.traits["Sized2"].supers, vec!["Named".to_string()]);
    ext.assume_complete = true;

    let graph = rua::load_module_graph_with("main", &loader, &ext);
    let msgs: Vec<String> = graph
        .modules
        .iter()
        .flat_map(|m| m.diagnostics.iter().map(|d| d.message.clone()))
        .collect();
    assert!(
        msgs.iter()
            .any(|m| m.contains("to implement `Named` too")),
        "should point out the missing supertrait: {msgs:?}"
    );
}

#[test]
fn implementing_both_the_trait_and_its_supertrait_passes() {
    let src = r#"
struct S { n: int }

impl Named for S {
    fn label(self) -> string { return "s"; }
}

impl Sized2 for S {
    fn size(self) -> int { return self.n; }
}

fn main() -> int {
    let s = S { n: 4 };
    return s.size();
}
"#;
    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = rua::ExternalSymbols::default();
    rua::std::declare(&mut ext);
    __rua_interface_Named(&mut ext);
    __rua_interface_Sized2(&mut ext);
    ext.assume_complete = true;

    let graph = rua::load_module_graph_with("main", &loader, &ext);
    let msgs: Vec<String> = graph
        .modules
        .iter()
        .flat_map(|m| m.diagnostics.iter().map(|d| d.message.clone()))
        .collect();
    assert!(msgs.is_empty(), "both are implemented, so nothing should be reported: {msgs:?}");

    let mut cc = Compiler::new(Box::new(loader));
    for h in rua::std::hosts() {
        cc = cc.with_host(h.name, h.params.len());
    }
    let unit = cc.compile_graph(&graph).expect("compilation should not fail");
    let mut vm = rua::Vm::new();
    rua::std::install(&mut vm);
    vm.attach_unit(Arc::clone(&unit));
    let v = vm.call(&unit, "main::main").expect("the run should not fail");
    assert_eq!(vm.display_value(&v), "4");
}

// ---------------------------------------------------------------------------
// 默认方法：实现在 Rust 侧，不进脚本契约
// ---------------------------------------------------------------------------

#[test]
fn a_default_method_runs_on_the_rust_side_and_calls_back() {
    let src = r#"
struct P { n: string }

impl Greet for P {
    fn name(self) -> string { return self.n; }
}

fn main() -> string {
    let p = P { n: "rua" };
    return __host_greet_hello(p);
}
"#;
    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = rua::ExternalSymbols::default();
    rua::std::declare(&mut ext);
    __rua_interface_Greet(&mut ext);
    ext.declare_host_fn_full(
        __RUA_DECL_GREET_HELLO.0,
        __RUA_DECL_GREET_HELLO.1,
        __RUA_DECL_GREET_HELLO.2,
    );
    // 默认方法不进 trait 形状：脚本只该看到 `name`
    let shape: Vec<&str> = ext.traits["Greet"]
        .methods
        .iter()
        .map(|m| m.name.as_str())
        .collect();
    assert_eq!(shape, vec!["name"]);
    ext.assume_complete = true;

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
    cc = cc.with_host(__RUA_DECL_GREET_HELLO.0, __RUA_DECL_GREET_HELLO.1.len());
    let unit = cc.compile_graph(&graph).expect("compilation should not fail");

    let mut vm = rua::Vm::new();
    rua::std::install(&mut vm);
    __rua_install_greet_hello(&mut vm);
    vm.attach_unit(Arc::clone(&unit));

    let v = vm.call(&unit, "main::main").expect("the run should not fail");
    assert_eq!(vm.display_value(&v), "hi rua");
}

// ---------------------------------------------------------------------------
// 宿主声明了没导出的 trait：分析入口拦
// ---------------------------------------------------------------------------

#[test]
fn a_dyn_param_of_an_undeclared_trait_is_reported_at_load() {
    let src = "fn main() -> int { return 0; }";
    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = rua::ExternalSymbols::default();
    rua::std::declare(&mut ext);
    // 手工声明一个 `dyn Display` 形参，却从不 declare_trait("Display", ..)
    ext.declare_host_fn_full("host_show", &["dyn Display"], Some("string"));
    ext.assume_complete = true;

    let graph = rua::load_module_graph_with("main", &loader, &ext);
    let msgs: Vec<String> = graph
        .modules
        .iter()
        .flat_map(|m| m.diagnostics.iter().map(|d| d.message.clone()))
        .collect();
    assert!(
        msgs.iter().any(|m| m.contains("`dyn Display`")
            && m.contains("is not exported")),
        "should be named during loading: {msgs:?}"
    );
}

// ---------------------------------------------------------------------------
// trait object 形参：`impl T` / `Box<dyn T>` / `&dyn T`
// ---------------------------------------------------------------------------

#[test]
fn all_three_trait_object_shapes_accept_a_script_object() {
    let src = r#"
struct Sq { side: int }

impl Shape for Sq {
    fn area(self) -> int { return self.side * self.side; }
}

fn main() -> int {
    let s = Sq { side: 3 };
    return __host_area_of_impl(s) + __host_area_of_box(s) + __host_area_of_ref(s);
}
"#;
    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = rua::ExternalSymbols::default();
    rua::std::declare(&mut ext);
    __rua_interface_Shape(&mut ext);
    let decls = [
        __RUA_DECL_AREA_OF_IMPL,
        __RUA_DECL_AREA_OF_BOX,
        __RUA_DECL_AREA_OF_REF,
    ];
    for d in decls {
        // 脚本侧一律声明成 `dyn Shape`，三种宿主写法在签名上不可区分
        assert_eq!(d.1, &["dyn Shape"]);
        ext.declare_host_fn_full(d.0, d.1, d.2);
    }
    ext.assume_complete = true;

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
    for d in decls {
        cc = cc.with_host(d.0, d.1.len());
    }
    let unit = cc.compile_graph(&graph).expect("compilation should not fail");

    let mut vm = rua::Vm::new();
    rua::std::install(&mut vm);
    __rua_install_area_of_impl(&mut vm);
    __rua_install_area_of_box(&mut vm);
    __rua_install_area_of_ref(&mut vm);
    vm.attach_unit(Arc::clone(&unit));

    let v = vm.call(&unit, "main::main").expect("the run should not fail");
    assert_eq!(vm.display_value(&v), "27");
}

// ---------------------------------------------------------------------------
// 嵌套 `mod`：层级关系由每一层自己声明
// ---------------------------------------------------------------------------

/// 两层都标了 `#[rua::module]`：外层调内层的 declare/install，方法清单也合并。
#[rua::module]
mod tree {
    #[rua::module(name = "leaf")]
    pub mod leaf {
        #[rua::func(method = "int.mod3")]
        pub fn mod3(x: i64) -> i64 {
            x % 3
        }
    }
}

/// 内层**没标** `#[rua::module]`：外层不跟进，成员留在根命名空间。
#[rua::module]
mod loose {
    pub mod stray {
        #[rua::func]
        pub fn solo(x: i64) -> i64 {
            x + 100
        }
    }
}

#[test]
fn nested_module_reaches_the_inner_module_macro() {
    // 内层自己那份清单（`name = "leaf"` 决定 `__RUA_METHODS_LEAF` 这个名字）
    assert_eq!(tree::__RUA_METHODS_LEAF.len(), 1);
    // 外层合并了内层的条目（常量切片拼不了，是重新枚举出来的）
    assert_eq!(__RUA_METHODS_TREE, &[("int", "mod3")]);

    let src = "fn main() -> int { return (10).mod3(); }";
    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = rua::ExternalSymbols::default();
    rua::std::declare(&mut ext);
    // 只调外层：内层那条由它自己带进来
    __rua_tree_declare(&mut ext);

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
    cc = cc.with_type_methods(__RUA_METHODS_TREE);
    let unit = cc.compile_graph(&graph).expect("compilation should not fail");

    let mut vm = rua::Vm::new();
    rua::std::install(&mut vm);
    __rua_tree_install(&mut vm);
    vm.attach_unit(Arc::clone(&unit));

    let v = vm.call(&unit, "main::main").expect("the run should not fail");
    assert_eq!(vm.display_value(&v), "1");
}

#[test]
fn a_nested_mod_without_its_own_macro_is_not_taken_over() {
    // 成员自己的名字还是根命名空间下那个，外层没有替它改名
    assert_eq!(loose::stray::__RUA_DECL_SOLO.0, "__host_solo");

    let src = "fn main() -> int { return __host_solo(1); }";
    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = rua::ExternalSymbols::default();
    rua::std::declare(&mut ext);
    __rua_loose_declare(&mut ext);

    let graph = rua::load_module_graph_with("main", &loader, &ext);
    let mut cc = Compiler::new(Box::new(loader));
    for h in rua::std::hosts() {
        cc = cc.with_host(h.name, h.params.len());
    }
    // 外层不该替没声明层级的内层登记成员 —— 编译期必须看得见这个缺口
    let err = match cc.compile_graph(&graph) {
        Ok(_) => panic!("the outer module must not register `stray::solo`"),
        Err(e) => e,
    };
    assert!(
        format!("{err:?}").contains("__host_solo"),
        "the error should name it: {err:?}"
    );
}

// ---------------------------------------------------------------------------
// `#[rua::impls]` 里的关联函数：没有 `self` 就是 `Vec3::new(..)`
// ---------------------------------------------------------------------------

#[rua::ty]
struct Vec3 {
    pub x: f64,
    pub y: f64,
}

#[rua::impls]
impl Vec3 {
    /// 关联函数：脚本里写 `Vec3::new(3.0, 4.0)`
    pub fn new(x: f64, y: f64) -> Vec3 {
        Vec3 { x, y }
    }

    /// 实例方法：脚本里写 `v.len_sq()`
    pub fn len_sq(&self) -> f64 {
        self.x * self.x + self.y * self.y
    }
}

#[test]
fn assoc_function_declared_inside_impls() {
    // 两份清单分工清楚：关联函数进 `hosts`（走 `Call` 直调名字），
    // 实例方法进 `type_methods`（影响静态调用点判定）。宿主不用手抄任何名字。
    assert_eq!(__RUA_HOSTS_VEC3, [("Vec3::new", 2)].as_slice());
    assert_eq!(__RUA_METHODS_VEC3, [("Vec3", "len_sq")].as_slice());

    let src = r#"
struct Vec3 { x: float, y: float }

fn main() -> float {
    let v = Vec3::new(3.0, 4.0);
    return v.len_sq();
}
"#;
    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = rua::ExternalSymbols::default();
    rua::std::declare(&mut ext);
    __rua_ty_Vec3(&mut ext);
    __rua_methods_Vec3_declare(&mut ext);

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
    cc = cc
        .with_hosts(__RUA_HOSTS_VEC3)
        .with_type_methods(__RUA_METHODS_VEC3);
    let unit = cc.compile_graph(&graph).expect("compilation should not fail");

    let mut vm = rua::Vm::new();
    rua::std::install(&mut vm);
    __rua_methods_Vec3(&mut vm);
    vm.attach_unit(Arc::clone(&unit));

    let v = vm.call(&unit, "main::main").expect("the run should not fail");
    assert_eq!(vm.display_value(&v), "25", "3 + 4 should be 25");
}

