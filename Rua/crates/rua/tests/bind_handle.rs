//! 句柄：`#[rua::handle]` 把 Rust 对象以**引用**交给脚本。
//!
//! 和 `#[rua::ty]` 的分工是一句话：**数据走值，身份走句柄**。`Counter` 有可变
//! 状态、宿主手里也留着一份，脚本改的必须是那一个 —— 所以过边界时只递一个
//! 8 字节的 `GcRef`，不拷字段。
//!
//! 这里测的都是"值投影做不到的事"：
//! - 方法里 `&mut self` 真改到宿主那个对象（`Rc::strong_count` 证明没复制）
//! - 脚本造不出句柄（对象在宿主那边，`Counter { … }` 没有意义）
//! - 借不到时给明确错误，而不是 panic

#![allow(dead_code)]

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use rua::bridge::RuaHandle;
use rua::core::MemoryLoader;
use rua::{Compiler, ExternalSymbols, Value, Vm};

/// 一个"身份"型对象：有可变状态，宿主也持有同一份。
struct Counter {
    n: i64,
    label: String,
}

#[rua::handle]
impl Counter {
    /// 构造器：返回自身的关联函数。脚本侧 `Counter { n: 5 }` 就调它。
    fn new(n: i64) -> Counter {
        Counter {
            n,
            label: "new".to_string(),
        }
    }

    /// `&mut self`：改的是宿主那个对象。
    fn add(&mut self, d: i64) -> i64 {
        self.n += d;
        self.n
    }

    /// `&self`：只读。
    fn get(&self) -> i64 {
        self.n
    }

    /// 返回值不是 `Value`：`String` 走 `RuaTy`，和值投影一样。
    fn tag(&self) -> String {
        self.label.clone()
    }
}

/// 句柄也能按 trait impl 导出：Rust 侧写好的实现不该为脚本再抄一遍。
///
/// 值投影那边（`#[rua::impls] impl Trait for T`）一直可以，句柄这边以前拒收 ——
/// 不对称。调用形式都是 `<T as Trait>::m`，差别只在 `self` 从哪来。
#[rua::interface]
pub trait Sink {
    fn write(&mut self, s: String) -> i64;
}

#[rua::handle]
impl Sink for Counter {
    fn write(&mut self, s: String) -> i64 {
        self.label = s;
        self.label.len() as i64
    }
}

fn declare(ext: &mut ExternalSymbols) {
    rua::std::declare(ext);
    __rua_methods_Counter_declare(ext);
    __rua_methods_Counter_Sink_declare(ext);
    // 造一个句柄给脚本：宿主函数返回 `Counter`（句柄类型名）。
    ext.declare_host_fn_full("new_counter", &[], Some("Counter"));
}

fn run(src: &str) -> (String, Rc<RefCell<Counter>>) {
    let shared = Rc::new(RefCell::new(Counter {
        n: 0,
        label: "c".to_string(),
    }));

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
    cc = cc.with_host("new_counter", 0);
    // `Counter::new` 由宏生成的清单带进来，不用手抄。
    cc = cc.with_hosts(__RUA_HOSTS_COUNTER);
    let unit = cc
        .with_type_methods(__RUA_METHODS_COUNTER).with_type_methods(__RUA_METHODS_COUNTER_SINK)
        .with_externals(&ext)
        .compile_graph(&graph)
        .unwrap_or_else(|e| panic!("compilation failed: {}", e.message));

    let mut vm = Vm::new();
    rua::std::install(&mut vm);
    __rua_methods_Counter(&mut vm);
    __rua_methods_Counter_Sink(&mut vm);
    let give = Rc::clone(&shared);
    vm.register("new_counter", move |vm: &mut Vm, _args: &[Value]| {
        Ok(<Counter as RuaHandle>::share_rc(Rc::clone(&give), vm))
    });
    // `Counter { n: 5 }` 背后的工厂：宏把它登记成 `Counter::new`，
    // `__rua_methods_Counter(vm)` 里已经 register 过了。
    vm.attach_unit(Arc::clone(&unit));

    let v = vm.call(&unit, "main::main").expect("the run should not fail");
    (vm.display_value(&v), shared)
}

/// 宿主交给脚本的那个对象就是脚本在改的那个 —— 中间没有拷贝。
#[test]
fn handle_method_mutates_the_host_object() {
    let (out, shared) = run(
        r#"
fn main() -> int {
    let c = new_counter();
    c.add(5);
    c.add(3);
    c.get()
}
"#,
    );
    assert_eq!(out, "8");
    // 宿主侧读到的是脚本改过的值 —— 这就是"同一个对象"的证据。
    // 若过边界时做了值投影，宿主这份会还是 0。
    assert_eq!(shared.borrow().n, 8);
}

/// `&self` 方法照读，返回的 `String` 照常走值映射。
#[test]
fn handle_read_only_method_returns_values() {
    let (out, shared) = run(
        r#"
fn main() -> string {
    let c = new_counter();
    c.tag()
}
"#,
    );
    assert_eq!(out, "c");
    assert_eq!(shared.borrow().n, 0);
}

/// 没有构造器的句柄造不出来：对象在 Rust 那边，字面量没有实体。
///
/// 这里故意**不**声明构造器 —— 同一份脚本在声明了 `Counter { n }` 的情况下
/// 是合法的（见 `a_handle_can_be_built_with_a_literal`）。
#[test]
fn script_cannot_construct_a_handle_without_a_ctor() {
    let inner = MemoryLoader::new(vec![(
        "main".to_string(),
        r#"
fn main() -> int {
    let c = Counter { n: 1 };
    0
}
"#
        .to_string(),
    )]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = ExternalSymbols::default();
    declare(&mut ext);
    ext.handle_ctors.clear();
    let graph = rua::load_module_graph_with("main", &loader, &ext);
    let diags: Vec<String> = graph
        .modules
        .iter()
        .flat_map(|m| m.diagnostics.iter().map(|d| d.message.clone()))
        .collect();
    let all = diags.join("; ");
    assert!(
        all.contains("Counter") || all.contains("host handle") || all.contains("cannot be built"),
        "should report that it cannot be built, got: {all} (handle registered={}, diags={})",
        ext.is_handle("Counter"),
        diags.len()
    );
}

/// 句柄类型能当参数标注 —— 宿主收句柄时按名字查类型。
#[test]
fn handle_type_is_a_usable_annotation() {
    let (out, _shared) = run(
        r#"
fn main() -> int {
    let c: Counter = new_counter();
    c.add(1)
}
"#,
    );
    assert_eq!(out, "1");
}

/// 宿主正 `borrow_mut` 着的时候脚本再调方法：给一条明确错误，不是 panic。
///
/// 这就是 `try_borrow_mut` 而不是 `borrow_mut` 的原因 —— 同一个对象同时被借两次
/// 是脚本能写出来的事（宿主回调、重入），崩掉整个进程是最坏的处理方式。
#[test]
fn borrowing_a_busy_handle_reports_clearly() {
    let shared = Rc::new(RefCell::new(Counter {
        n: 0,
        label: "c".to_string(),
    }));

    let inner = MemoryLoader::new(vec![(
        "main".to_string(),
        r#"
fn inner() -> int {
    let c = new_counter();
    c.add(1)
}

fn main() -> int {
    probe()
}
"#
        .to_string(),
    )]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = ExternalSymbols::default();
    declare(&mut ext);
    ext.declare_host_fn_full("probe", &[], Some("int"));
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
    cc = cc.with_host("new_counter", 0).with_host("probe", 0);
    let unit = cc
        .with_type_methods(__RUA_METHODS_COUNTER).with_type_methods(__RUA_METHODS_COUNTER_SINK)
        .with_externals(&ext)
        .compile_graph(&graph)
        .unwrap_or_else(|e| panic!("compilation failed: {}", e.message));

    let mut vm = Vm::new();
    rua::std::install(&mut vm);
    __rua_methods_Counter(&mut vm);
    __rua_methods_Counter_Sink(&mut vm);
    let give = Rc::clone(&shared);
    vm.register("new_counter", move |vm: &mut Vm, _args: &[Value]| {
        Ok(<Counter as RuaHandle>::share_rc(Rc::clone(&give), vm))
    });
    // `probe` 先把对象借走，再让脚本去改它 —— 那句 `add` 必须失败而不是崩。
    let busy = Rc::clone(&shared);
    let u = Arc::clone(&unit);
    vm.register("probe", move |vm: &mut Vm, _args: &[Value]| {
        let _guard = busy.borrow_mut();
        vm.call(&u, "main::inner")
    });
    vm.attach_unit(Arc::clone(&unit));

    let err = vm.call(&unit, "main::main").unwrap_err();
    assert!(
        err.message.contains("is already in use"),
        "should say the value is borrowed away, got: {}",
        err.message
    );
}

// ---------------------------------------------------------------------------
// 同一个 Rust 类型，两种导法：脚本名不同，所以脚本里看得见区别。
// ---------------------------------------------------------------------------

/// `val::Gauge` 是**值**：脚本拿到一份拷下来的字段。
#[rua::ty(module = "val")]
struct Gauge {
    v: i64,
}

/// `hnd::Gauge` 是**句柄**：脚本拿到同一个对象。
///
/// 同一个 Rust 类型既能拷也能递，这件事本身不矛盾 —— 矛盾的是"同一个脚本名下
/// 有时拷有时递"，那脚本侧看不出来。所以规则是：两种导法必须用两个脚本名
/// （两个 `module` 前缀是最省事的做法），同名直接编译失败。
#[rua::handle(module = "hnd")]
impl Gauge {
    fn bump(&mut self) -> i64 {
        self.v += 1;
        self.v
    }
}

#[test]
fn one_rust_type_can_be_both_value_and_handle() {
    let shared = Rc::new(RefCell::new(Gauge { v: 0 }));

    let inner = MemoryLoader::new(vec![(
        "main".to_string(),
        r#"
fn main() -> int {
    let snap = val::Gauge { v: 7 };
    let live = new_gauge();
    live.bump();
    live.bump();
    snap.v + live.bump()
}
"#
        .to_string(),
    )]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = ExternalSymbols::default();
    rua::std::declare(&mut ext);
    __rua_ty_Gauge(&mut ext);
    __rua_methods_Gauge_declare(&mut ext);
    ext.declare_host_fn_full("new_gauge", &[], Some("hnd::Gauge"));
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
    cc = cc.with_host("new_gauge", 0);
    let unit = cc
        .with_type_methods(__RUA_METHODS_GAUGE)
        .with_externals(&ext)
        .compile_graph(&graph)
        .unwrap_or_else(|e| panic!("compilation failed: {}", e.message));

    let mut vm = Vm::new();
    rua::std::install(&mut vm);
    __rua_methods_Gauge(&mut vm);
    let give = Rc::clone(&shared);
    vm.register("new_gauge", move |vm: &mut Vm, _args: &[Value]| {
        Ok(<Gauge as RuaHandle>::share_rc(Rc::clone(&give), vm))
    });
    vm.attach_unit(Arc::clone(&unit));

    let v = vm.call(&unit, "main::main").expect("the run should not fail");
    assert_eq!(vm.display_value(&v), "10");
    // 值那一半是快照（改不到宿主），句柄那一半改的就是这一个。
    assert_eq!(shared.borrow().v, 3);
}

/// 同一个对象交出去两次：两个槽，但 `==` 必须说它们相等。
///
/// 比槽号会给出 `false` —— 而它俩指的明明是同一个东西，`array.index_of`、
/// `dict` 的键、`match` 都跟着错。所以相等性比指针（`Rc::ptr_eq`），不比槽。
#[test]
fn the_same_object_is_equal_even_across_two_slots() {
    let (out, _s) = run(
        r#"
fn main() -> bool {
    let a = new_counter();
    let b = new_counter();
    a == b
}
"#,
    );
    assert_eq!(out, "true");
}

/// 句柄的 trait impl 也能导出成类型方法（`<Counter as Sink>::write`）。
#[test]
fn handle_trait_impl_method_is_exported() {
    let (out, shared) = run(
        r#"
fn main() -> int {
    let c = new_counter();
    c.write("hello")
}
"#,
    );
    assert_eq!(out, "5");
    assert_eq!(shared.borrow().label, "hello");
}

// ---------------------------------------------------------------------------
// 句柄进 `Option` / 容器：`File?` 这种"可能没有的对象"是最常见的形状。
// ---------------------------------------------------------------------------

/// 宿主交出去的三个入口，演示句柄的三种"值形态"。
fn open_counter(n: i64) -> Option<Rc<RefCell<Counter>>> {
    if n < 0 {
        None
    } else {
        Some(Rc::new(RefCell::new(Counter {
            n,
            label: "open".to_string(),
        })))
    }
}

#[rua::func(name = "maybe_counter")]
fn maybe_counter(n: i64) -> Option<Rc<RefCell<Counter>>> {
    open_counter(n)
}

/// `array<Counter>`：一组句柄。
#[rua::func(name = "three_counters")]
fn three_counters() -> Vec<Rc<RefCell<Counter>>> {
    (1..=3)
        .map(|i| {
            Rc::new(RefCell::new(Counter {
                n: i,
                label: "v".to_string(),
            }))
        })
        .collect()
}

/// 句柄当字段：整条记录仍然是值投影，其中一格是引用。
#[rua::ty]
struct Session {
    name: String,
    conn: Rc<RefCell<Counter>>,
}

#[rua::func(name = "echo_session")]
fn echo_session(s: Session) -> Session {
    s
}

fn declare_opt(ext: &mut ExternalSymbols) {
    declare(ext);
    __rua_ty_Session(ext);
    for (name, params, ret) in [
        __RUA_DECL_MAYBE_COUNTER,
        __RUA_DECL_THREE_COUNTERS,
        __RUA_DECL_ECHO_SESSION,
    ] {
        ext.declare_host_fn_full(name, params, ret);
    }
}

fn run_opt(src: &str) -> String {
    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = ExternalSymbols::default();
    declare_opt(&mut ext);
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
        __RUA_DECL_MAYBE_COUNTER,
        __RUA_DECL_THREE_COUNTERS,
        __RUA_DECL_ECHO_SESSION,
    ] {
        cc = cc.with_host(name, params.len());
    }
    let unit = cc
        .with_type_methods(__RUA_METHODS_COUNTER)
        .with_type_methods(__RUA_METHODS_COUNTER_SINK)
        .with_externals(&ext)
        .compile_graph(&graph)
        .unwrap_or_else(|e| panic!("compilation failed: {}", e.message));

    let mut vm = Vm::new();
    rua::std::install(&mut vm);
    __rua_methods_Counter(&mut vm);
    __rua_methods_Counter_Sink(&mut vm);
    __rua_install_maybe_counter(&mut vm);
    __rua_install_three_counters(&mut vm);
    __rua_install_echo_session(&mut vm);
    vm.attach_unit(Arc::clone(&unit));
    let v = vm.call(&unit, "main::main").expect("the run should not fail");
    vm.display_value(&v)
}

/// `Counter?`：`None` 就是脚本侧的 `None`，有就是句柄。
#[test]
fn optional_handle_is_nullable_in_script() {
    let out = run_opt(
        r#"
fn main() -> int {
    let c = maybe_counter(7);
    match c {
        None => 0,
        v => v.add(1),
    }
}
"#,
    );
    assert_eq!(out, "8");
}

/// 同一个 `Counter?` 拿到 `None` 时走另一条分支。
#[test]
fn optional_handle_reads_none() {
    let out = run_opt(
        r#"
fn main() -> int {
    let c = maybe_counter(-1);
    match c {
        None => 42,
        v => v.get(),
    }
}
"#,
    );
    assert_eq!(out, "42");
}

/// `array<Counter>`：一组句柄，元素照样能调方法。
#[test]
fn array_of_handles_works() {
    let out = run_opt(
        r#"
fn main() -> int {
    let cs = three_counters();
    let total = 0;
    for c in cs {
        total = total + c.add(10);
    }
    total
}
"#,
    );
    // 每次 add(10) 返回自己的新值：11 + 12 + 13 = 36
    assert_eq!(out, "36");
}

/// 句柄当字段：外面是值投影（整条拷），里面那一格仍是引用。
#[test]
fn handle_field_inside_a_value_struct() {
    let out = run_opt(
        r#"
fn main() -> int {
    let cs = three_counters();
    let s = Session { name: "x", conn: cs[0] };
    let back = echo_session(s);
    back.conn.add(5)
}
"#,
    );
    // `cs[0]` 的 n 是 1，`add(5)` → 6
    assert_eq!(out, "6");
}

/// 别的 `Vm` 的句柄必须被拒 —— 槽号是各 VM 自己的下标。
///
/// 不校验 `owner` 的话，两个 VM 的第 0 个宿主槽都是真实存在的槽，
/// `downcast` 又恰好同类型，于是**静默拿到另一个 VM 的对象**：脚本读到的是
/// 别人的状态，改也改在别人身上。这类错查起来最费时间。
#[test]
fn a_handle_from_another_vm_is_refused() {
    let mut vm1 = Vm::new();
    let mine = Counter::share_rc(
        Rc::new(RefCell::new(Counter {
            n: 1,
            label: "a".to_string(),
        })),
        &mut vm1,
    );

    let mut vm2 = Vm::new();
    // vm2 自己的第 0 个槽 —— 和 vm1 那个句柄的槽号撞上。
    let theirs = Counter::share_rc(
        Rc::new(RefCell::new(Counter {
            n: 999,
            label: "b".to_string(),
        })),
        &mut vm2,
    );
    let got = <Counter as RuaHandle>::from_handle(&vm2, &theirs)
        .unwrap()
        .borrow()
        .n;
    assert_eq!(got, 999);

    let err = match <Counter as RuaHandle>::from_handle(&vm2, &mine) {
        Ok(_) => panic!("a handle from another VM must not be reachable"),
        Err(e) => e,
    };
    assert!(
        err.message.contains("another VM"),
        "should say it is cross-VM, got: {}",
        err.message
    );
}

/// 同一个 `Rc` 反复交给脚本，只占一个槽。
///
/// 判据用 `Rc::strong_count`：复用槽意味着传进去的那个 clone 被丢掉，
/// 计数不会一次比一次高。宿主高频回调里每次递同一个连接就是这种形状，
/// 以前每递一次插一个槽，要等 GC 才回收。
#[test]
fn the_same_rc_reuses_one_slot() {
    let mut vm = Vm::new();
    rua::std::install(&mut vm);
    let c = Rc::new(RefCell::new(Counter {
        n: 0,
        label: "c".to_string(),
    }));

    let _first = <Counter as RuaHandle>::share_rc(Rc::clone(&c), &mut vm);
    let after_first = Rc::strong_count(&c);
    let _second = <Counter as RuaHandle>::share_rc(Rc::clone(&c), &mut vm);
    let after_second = Rc::strong_count(&c);

    assert_eq!(
        after_first, after_second,
        "handing over the same Rc twice must not add a second slot (count went {after_first} -> {after_second})"
    );

    // 不同对象照旧各有各的槽。
    let other = Rc::new(RefCell::new(Counter {
        n: 7,
        label: "d".to_string(),
    }));
    let other_count = Rc::strong_count(&other);
    let _third = <Counter as RuaHandle>::share_rc(Rc::clone(&other), &mut vm);
    assert!(
        Rc::strong_count(&other) > other_count,
        "a different object must still get its own slot"
    );
}

/// `v as Counter` 判得出来。
///
/// 句柄在 `Unit.types` 里是一个零字段的 `TypeKind::Handle`，目的只有一个：
/// 让 `Op::IsType` 有一个编号可带。运行期按槽里的类型名回查 —— `Value::Host`
/// 本身不带编号。
#[test]
fn a_handle_can_be_checked_with_as() {
    let (out, _) = run(
        r#"
fn probe(v: any) -> string {
    match v {
        Counter => "yes",
        _ => "no",
    }
}

fn main() -> string {
    let c = new_counter();
    probe(c)
}
"#,
    );
    assert_eq!(out, "yes");
}

/// 不是句柄时必须为假 —— 否则这条通道退化成"永远通过"。
#[test]
fn as_handle_is_false_for_other_values() {
    let (out, _) = run(
        r#"
fn probe(v: any) -> string {
    match v {
        Counter => "yes",
        _ => "no",
    }
}

fn main() -> string {
    probe(42)
}
"#,
    );
    assert_eq!(out, "no");
}

/// `Counter { n: 20 }`：句柄字面量是一次宿主工厂调用，不是写内存。
///
/// 生成的代码和手写 `Counter::new(20)` 逐字节相同 —— 名字到位置的映射
/// 在编译期就消失了。
#[test]
fn a_handle_can_be_built_with_a_literal() {
    let (out, _) = run(
        r#"
fn main() -> int {
    let c = Counter { n: 20 };
    c.add(2)
}
"#,
    );
    assert_eq!(out, "22");
}

/// 参数名拼错：编译期报，不到运行期。
#[test]
fn a_handle_literal_rejects_unknown_parameter() {
    let src = r#"
fn main() -> int {
    let c = Counter { m: 20 };
    c.get()
}
"#;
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
    assert!(
        diags.iter().any(|d| d.contains("no parameter `m`")),
        "expected a constructor parameter error, got: {diags:?}"
    );
}
