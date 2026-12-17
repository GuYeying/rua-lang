//! 跨 Rust 对象协议：`ScriptObject<T>` + `ScriptView<'a, T>`。
//!
//! 这里验证的是“Rust 长期持有脚本对象，跨调用 / 跨 GC 调它的 trait 方法”：
//! - `Pin` 后的对象即使脚本栈上已经没有任何引用，GC 也不能回收；
//! - `Clone` 共享根，最后一个副本 `Drop` 后由 VM 在安全点自动释放；
//! - VM 重新 `attach_unit` 或换一个 VM 后，旧句柄报 `StaleObject`；
//! - 挂载时校验 trait，`any` 绕过静态检查也会在挂载阶段失败；
//! - 旧 epoch 的释放请求不会误伤新产物复用出来的同号槽。

use std::cell::RefCell;
use std::sync::Arc;

use rua::core::MemoryLoader;
use rua::bridge::ScriptObject;
use rua::Compiler;
use rua::ExternalSymbols;

use demo::Bump;

thread_local! {
    static SLOT: RefCell<Option<ScriptObject<dyn Bump>>> = const { RefCell::new(None) };
}

#[rua::module(name = "demo")]
mod demo {
    use super::SLOT;
    use rua::bridge::ScriptObject;

    #[rua::interface]
    pub trait Bump {
        fn bump(&mut self, by: i64);
        fn value(&self) -> i64;
    }

    /// 参数写成 `ScriptObject<dyn Bump>`：宏自动把脚本对象放进根表并校验
    /// 接口实现；宿主可以长期保存这个句柄。`vm: &mut Vm` 是宿主专用参数，
    /// 不进脚本签名，用来在当前调用内取临时视图。
    #[rua::func]
    pub fn attach(vm: &mut rua::Vm, obj: ScriptObject<dyn Bump>) -> i64 {
        // 立即视图可用：先加 1，随后宿主通过同一个根化句柄读到的应是同一个对象。
        let mut view = obj.bind(vm).expect("bind while attaching");
        view.bump(1);
        drop(view);
        SLOT.with(|s| *s.borrow_mut() = Some(obj));
        123
    }

    /// 给“静态检查被 any 绕过”的测试用：不提前操作对象，只尝试 pin。
    #[rua::func]
    pub fn attach_plain(obj: ScriptObject<dyn Bump>) -> i64 {
        let _ = obj;
        0
    }

    #[rua::func]
    pub fn pinned_count(vm: &mut rua::Vm) -> i64 {
        vm.pinned_object_count() as i64
    }
}

fn take_slot() -> Option<ScriptObject<dyn Bump>> {
    SLOT.with(|s| s.borrow_mut().take())
}

fn clear_slot() {
    SLOT.with(|s| *s.borrow_mut() = None);
}

fn build(src: &str) -> (Option<Arc<rua::Unit>>, Vec<String>) {
    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = ExternalSymbols::default();
    rua::std::declare(&mut ext);
    __rua_demo_declare(&mut ext);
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
    cc = cc.with_hosts(__RUA_HOSTS_DEMO);
    let unit = cc
        .compile_graph(&graph)
        .unwrap_or_else(|e| panic!("compilation failed: {}", e.message));
    (Some(unit), Vec::new())
}

fn make_vm(unit: &Arc<rua::Unit>) -> rua::Vm {
    let mut vm = rua::Vm::new();
    rua::std::install(&mut vm);
    __rua_demo_install(&mut vm);
    vm.attach_unit(Arc::clone(unit));
    vm
}

const BUMP_SRC: &str = r#"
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
    let c = Counter { n: 10 };
    let ok = demo::attach(c);
    return ok + demo::pinned_count();
}
"#;

#[test]
fn script_object_survives_gc_clone_and_raii_release() {
    clear_slot();
    let (unit, diags) = build(BUMP_SRC);
    assert!(diags.is_empty(), "analysis should pass: {diags:?}");
    let unit = unit.expect("unit");
    let mut vm = make_vm(&unit);

    let v = vm.call(&unit, "main::main").expect("script main");
    assert_eq!(vm.display_value(&v), "124"); // 123 + 1 pinned

    let handle = take_slot().expect("attach should store a ScriptObject");
    assert_eq!(vm.pinned_object_count(), 1);

    // 脚本 main 已返回，局部变量 c 不在栈上；强制 GC 后对象必须仍被根表钉住。
    vm.collect();
    vm.collect();
    assert_eq!(vm.pinned_object_count(), 1);

    // Clone 共享同一个根：丢掉原副本后，克隆副本仍能调用。
    let clone = handle.clone();
    assert_eq!(clone, handle);
    drop(handle);
    vm.collect();
    assert_eq!(vm.pinned_object_count(), 1, "a live clone keeps the root");

    // 类型化视图：直接走 trait 方法，不需要写字符串方法名。
    let mut view = clone.bind(&mut vm).expect("bind typed view");
    view.bump(5);
    assert_eq!(view.value(), 16, "10 + 1 at attach + 5 now");
    drop(view);

    // 按名调用走同一个根与同一个对象。
    let out = vm
        .call_script(&clone, "value", &[])
        .expect("call_script by name");
    assert_eq!(vm.display_value(&out), "16");

    // 最后一个副本 Drop：释放请求由 VM 在下一个安全点回收。
    drop(clone);
    vm.collect();
    assert_eq!(vm.pinned_object_count(), 0);
}

#[test]
fn typed_view_and_direct_pin_api_agree_on_identity() {
    clear_slot();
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
fn make() -> Counter { return Counter { n: 9 }; }
fn main() -> int { return demo::pinned_count(); }
"#;
    let (unit, diags) = build(src);
    assert!(diags.is_empty(), "{diags:?}");
    let unit = unit.expect("unit");
    let mut vm = make_vm(&unit);

    let value = vm.call(&unit, "main::make").expect("make");
    let handle: ScriptObject<dyn Bump> = vm
        .pin_object_as::<dyn Bump>(value)
        .expect("Counter implements Bump");
    assert_eq!(vm.pinned_object_count(), 1);

    let mut view = handle.bind(&mut vm).expect("bind");
    view.bump(3);
    assert_eq!(view.value(), 12);
    drop(view);

    let out = vm.call_script(&handle, "value", &[]).expect("call_script");
    assert_eq!(vm.display_value(&out), "12");
    drop(handle);
    vm.collect();
    assert_eq!(vm.pinned_object_count(), 0);
}

#[test]
fn untyped_pin_object_keeps_object_alive_and_callable() {
    clear_slot();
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
fn make() -> Counter { return Counter { n: 4 }; }
fn main() -> int { return 0; }
"#;
    let (unit, diags) = build(src);
    assert!(diags.is_empty(), "{diags:?}");
    let unit = unit.expect("unit");
    let mut vm = make_vm(&unit);

    let value = vm.call(&unit, "main::make").expect("make");
    let handle = vm.pin_object(value).expect("untyped pin");
    vm.collect();
    let out = vm
        .call_script(&handle, "bump", &[rua::Value::Int(2)])
        .expect("bump");
    assert_eq!(vm.display_value(&out), "None");
    let out = vm.call_script(&handle, "value", &[]).expect("value");
    assert_eq!(vm.display_value(&out), "6");
    drop(handle);
    vm.collect();
    assert_eq!(vm.pinned_object_count(), 0);
}

#[test]
fn reattach_invalidates_old_handles_and_old_release_cannot_hit_new_slot() {
    clear_slot();
    let (unit1, diags) = build(BUMP_SRC);
    assert!(diags.is_empty(), "{diags:?}");
    let unit1 = unit1.expect("unit1");
    let mut vm = make_vm(&unit1);
    vm.call(&unit1, "main::main").expect("main1");
    let old = take_slot().expect("old handle");

    // 换产物：旧根表清空、旧句柄全部失效。
    let (unit2, diags) = build(BUMP_SRC);
    assert!(diags.is_empty(), "{diags:?}");
    let unit2 = unit2.expect("unit2");
    vm.attach_unit(Arc::clone(&unit2));
    vm.collect();
    assert_eq!(vm.pinned_object_count(), 0);
    assert_eq!(
        old.bind(&mut vm).unwrap_err().kind,
        rua::ErrorKind::StaleObject
    );
    assert_eq!(
        vm.call_script(&old, "value", &[]).unwrap_err().kind,
        rua::ErrorKind::StaleObject
    );

    // 新产物上重建对象，槽位会被复用；旧句柄之后析构时投递的释放请求
    // 带旧 epoch，不能释放这个新对象。
    vm.call(&unit2, "main::main").expect("main2");
    let new = take_slot().expect("new handle");
    assert_eq!(vm.pinned_object_count(), 1);
    drop(old);
    vm.collect();
    assert_eq!(
        vm.pinned_object_count(),
        1,
        "old epoch release must not free the new unit's slot"
    );
    let out = vm.call_script(&new, "value", &[]).expect("new still valid");
    assert_eq!(vm.display_value(&out), "11");

    // 另一个 VM 上使用该句柄：身份不同，必须报 stale，不能误释放。
    let mut vm_other = make_vm(&unit2);
    assert_eq!(
        new.bind(&mut vm_other).unwrap_err().kind,
        rua::ErrorKind::StaleObject
    );
    assert_eq!(
        vm_other.call_script(&new, "value", &[]).unwrap_err().kind,
        rua::ErrorKind::StaleObject
    );
    assert_eq!(vm_other.pinned_object_count(), 0);

    drop(new);
    vm_other.collect(); // 别的 VM 的 GC 不受影响
    vm.collect();
    assert_eq!(vm.pinned_object_count(), 0);
}

#[test]
fn interface_validation_rejects_missing_trait_and_non_object() {
    clear_slot();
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

struct Plain { n: int }
fn main() -> int {
    let x: any = Plain { n: 7 };
    return demo::attach_plain(x);
}
"#;
    let (unit, diags) = build(src);
    assert!(diags.is_empty(), "analysis should pass: {diags:?}");
    let unit = unit.expect("unit");
    let mut vm = make_vm(&unit);
    let err = vm.call(&unit, "main::main").unwrap_err();
    assert_eq!(err.kind, rua::ErrorKind::TraitNotImplemented);
    assert!(
        err.message.contains("does not implement trait"),
        "unexpected error: {}",
        err.message
    );
    assert_eq!(vm.pinned_object_count(), 0);

    let src = r#"
fn main() -> int {
    let x: any = 3;
    return demo::attach_plain(x);
}
"#;
    let (unit, diags) = build(src);
    assert!(diags.is_empty(), "analysis should pass: {diags:?}");
    let unit = unit.expect("unit");
    let mut vm = make_vm(&unit);
    let err = vm.call(&unit, "main::main").unwrap_err();
    assert_eq!(err.kind, rua::ErrorKind::TypeMismatch);
    assert!(
        err.message.contains("must be an object"),
        "unexpected error: {}",
        err.message
    );
    assert_eq!(vm.pinned_object_count(), 0);
}

#[test]
fn pin_object_as_unknown_trait_fails_at_pin_time() {
    clear_slot();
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
fn make() -> Counter { return Counter { n: 9 }; }
fn main() -> int { return 0; }
"#;
    let (unit, diags) = build(src);
    assert!(diags.is_empty(), "{diags:?}");
    let unit = unit.expect("unit");
    let mut vm = make_vm(&unit);
    let value = vm.call(&unit, "main::make").expect("make");

    struct NoSuchTrait;
    impl rua::bridge::RuaInterface for NoSuchTrait {
        const SCRIPT_NAME: &'static str = "NoSuchTrait";
    }
    // 用 `ScriptObject<NoSuchTrait>` 走 pin 入口；类型本身不需要是 trait object。
    let err = vm
        .pin_object_as::<NoSuchTrait>(value)
        .expect_err("unknown trait must fail at pin time");
    assert_eq!(err.kind, rua::ErrorKind::TraitNotImplemented);
    assert_eq!(vm.pinned_object_count(), 0);
}