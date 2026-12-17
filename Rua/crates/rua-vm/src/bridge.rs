//! 绑定宏的 trait 桥：把脚本对象包成 Rust 侧"能调方法"的东西。
//!
//! 这是 `#[rua::interface]` 生成 `impl Trait for RuaObj` 的落脚点。它做三件事：
//! 按名解析方法（走对象 descriptor，和解释器的动态派发同一条路）、把参数转成
//! `Value`、在当前执行流之上重入一次（[`Vm::call_nested`]）。
//!
//! **生命周期**：`RuaObj` 只能在"触发它的那次宿主调用"里用 —— 里面是
//! `*mut Vm`，不能存进全局、不能跨线程、不能跨两次 `vm.call`。生成的方法体
//! 只活在一次 `process(...)` 里，满足这个前提。

use std::cell::RefCell;
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::Arc;

use rua_bytecode::unit::Unit;
use rua_core::{ErrorKind, RuaError, Span, Value};

use crate::Vm;

/// 一个 Rust 类型 ↔ 脚本 `struct` 的双向转换（`#[rua::ty]` 生成实现）。
///
/// **是值语义，不是引用**：`to_value` 把字段拷进一个脚本对象，`from_value`
/// 再拷回来。脚本改字段不会回写 Rust 那个值，Rust 改也不会让脚本看见 ——
/// 它适合数据记录，不适合句柄/资源。要共享可变状态就得走 `RuaObj` 那半边
/// （脚本对象 → Rust trait）。
///
/// 之所以只能这样：当前 `Value` 没有"宿主对象"这个变体（`Kind` 编号 12–16
/// 那一批随 ctypes 一起删了），16 字节的表示也塞不进一个 fat pointer。
pub trait RuaTy: Sized {
    /// 脚本侧类型名。脚本里的 `struct` 声明必须用同一个名字。
    const NAME: &'static str;

    /// 按字段拷成一个脚本 `struct` 值。
    fn to_value(&self, vm: &mut Vm) -> Result<Value, RuaError>;

    /// 从脚本对象拷回来。字段缺失或类型不对就报错。
    fn from_value(vm: &Vm, v: &Value) -> Result<Self, RuaError>;
}

/// 宿主对象 ↔ 脚本句柄的双向桥（`#[rua::handle]` 生成实现）。
///
/// **是引用语义，不是值**：`into_handle` 把一个 Rust 对象放进 `Vm` 的宿主槽，
/// 脚本侧拿到的是指向它的 `GcRef`；`from_handle` 取回的是**同一个**对象的
/// `Rc<RefCell<T>>`，不是拷贝。这正是它和 [`RuaTy`] 的分工：
///
/// | | `RuaTy`（`#[rua::ty]`） | `RuaHandle`（`#[rua::handle]`） |
/// |---|---|---|
/// | 语义 | 值 | 引用 |
/// | 过边界 | 拷字段 | 递一个 8 字节 `GcRef` |
/// | 脚本侧大小 | 字段数 × 16 | 恒 16 |
/// | 适合 | 数据记录 | 文件、连接、锁、任何带 `Drop` 的 |
///
/// 脚本侧 `Value::Host(GcRef)` 是 16 字节常量 —— 不管 Rust 对象多大，句柄
/// 就是这个开销，这也是它比值投影省的地方。
///
/// `RefCell` 是因为 `&mut self` 的方法要真的改到那个对象上。代价是同一个对象
/// 不能被同时借两次：脚本在方法里回调同一个对象会拿到一条明确错误，
/// 而不是未定义行为（`try_borrow_mut`，不是 `borrow_mut`）。
pub trait RuaHandle: Sized + 'static {
    /// 脚本侧类型名。解析器认这个名字，`print` 与报错也用它。
    const NAME: &'static str;

    /// 把 Rust 对象交给脚本，房里新建一个 `Rc`（适合"交出去就不要了"）。
    fn into_handle(self, vm: &mut Vm) -> Value {
        Self::share(RefCell::new(self), vm)
    }

    /// 交出一个**已经存在**的对象：宿主手里那份 `Rc` 与脚本拿到的是同一个。
    ///
    /// 这是句柄的本义 —— `Rc` 计数加一，不是复制对象。宿主保留自己那份，
    /// 之后随时能读到脚本改过的值。
    fn share(this: RefCell<Self>, vm: &mut Vm) -> Value {
        Self::share_rc(std::rc::Rc::new(this), vm)
    }

    /// 同上，但直接给 `Rc`。
    fn share_rc(this: std::rc::Rc<RefCell<Self>>, vm: &mut Vm) -> Value {
        vm.host_object(this, Self::NAME)
    }

    /// 从脚本句柄取回那个对象（同一个，不是拷贝）。
    fn from_handle(vm: &Vm, v: &Value) -> Result<std::rc::Rc<RefCell<Self>>, RuaError> {
        vm.host_ref::<RefCell<Self>>(v).ok_or_else(|| {
            // 失败分三种，能给的具体一点就具体一点：压根不是句柄、句柄类型不对、
            // 句柄已经失效（GC 之后又用了旧值）或根本不是这个 VM 的。
            let msg = match vm.host_name(v) {
                Some(n) if n == Self::NAME => format!(
                    "`{}` handle is stale (an old value was used after a GC)",
                    Self::NAME
                ),
                Some(n) => format!("expected a `{}` handle, found `{n}`", Self::NAME),
                None if vm.host_foreign(v) => {
                    "this handle belongs to another VM — host objects are not shared across VMs, and each VM has its own slots"
                        .to_string()
                }
                None => format!("expected a `{}` handle, found `{:?}`", Self::NAME, v.kind()),
            };
            RuaError::new(ErrorKind::TypeMismatch, msg, Span::empty())
        })
    }
}

/// 句柄的**值形态**：`Rc<RefCell<T>>` 就是脚本侧那一个引用。
///
/// 有了这条，句柄才能出现在需要 `RuaTy` 的位置 —— `Option<Rc<RefCell<Conn>>>`
/// 映射成 `Conn?`（"可能没打开"），`Vec<Rc<RefCell<Conn>>>` 映射成 `array<Conn>`，
/// `#[rua::ty]` 的字段里也能放一个句柄。过边界时递的仍是那个 `GcRef`，不是对象：
/// `to_value` 是 `Rc::clone` + 查一次槽表（同一个 `Rc` 复用同一个槽，见
/// `Vm::alloc_host`），`from_value` 是 `from_handle`。
///
/// 注意它**不是** `T` 的 `RuaTy`：`&T` 手里没有宿主那份 `Rc`，硬映射只能靠
/// `clone` 出一个新对象 —— 那是值语义，正好是句柄要避免的事。
impl<T: RuaHandle> RuaTy for std::rc::Rc<RefCell<T>> {
    const NAME: &'static str = T::NAME;

    fn to_value(&self, vm: &mut Vm) -> Result<Value, RuaError> {
        Ok(<T as RuaHandle>::share_rc(std::rc::Rc::clone(self), vm))
    }

    fn from_value(vm: &Vm, v: &Value) -> Result<Self, RuaError> {
        <T as RuaHandle>::from_handle(vm, v)
    }
}

/// 接口在 Rust 侧的名字：`#[rua::interface]` 为 `dyn Trait` 生成实现，
/// 让 [`ScriptObject<T>`] / [`ScriptView<'_, T>`] 在挂载时能核对脚本对象
/// 确实实现了对应接口，而不是等到第一次回调才发现。
#[doc(hidden)]
pub trait RuaInterface {
    /// 脚本侧 trait 名（`#[rua::module]` 内的接口会带模块前缀）。
    const SCRIPT_NAME: &'static str;
}

/// 不绑定具体接口的根化对象标记：只要保活并按名调用时使用。
pub struct Untyped;

impl RuaInterface for Untyped {
    const SCRIPT_NAME: &'static str = "";
}

/// VM 根表里的内部凭证：记录槽位、generation、所属 VM 和产物代际。
///
/// 不公开给宿主；宿主拿到的是带 RAII 的 [`ScriptObject<T>`]，真正调用必须
/// 通过 [`ScriptObject::bind`] 或 [`Vm::call_script`]。
#[derive(Clone)]
pub(crate) struct ScriptRef {
    pub(crate) root: u32,
    pub(crate) generation: u32,
    pub(crate) vm_id: u64,
    pub(crate) unit_epoch: u64,
    pub(crate) unit: Arc<Unit>,
}

impl std::fmt::Debug for ScriptRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScriptRef")
            .field("root", &self.root)
            .field("generation", &self.generation)
            .field("vm_id", &self.vm_id)
            .field("unit_epoch", &self.unit_epoch)
            .finish()
    }
}

impl PartialEq for ScriptRef {
    fn eq(&self, other: &Self) -> bool {
        self.root == other.root
            && self.generation == other.generation
            && self.vm_id == other.vm_id
            && self.unit_epoch == other.unit_epoch
            && Arc::ptr_eq(&self.unit, &other.unit)
    }

}

impl Eq for ScriptRef {}

/// 最后一个 `ScriptObject` 副本析构时交给 VM 的释放请求。
///
/// `Drop` 不能借用 `&mut Vm`，所以只把请求放进共享队列；VM 在下一次
/// `collect` / `pin_object` 等安全点统一处理。
#[derive(Clone, Copy, Debug)]
pub(crate) struct RootRelease {
    pub(crate) root: u32,
    pub(crate) generation: u32,
    pub(crate) vm_id: u64,
    pub(crate) unit_epoch: u64,
}

pub(crate) struct RootInner {
    pub(crate) token: ScriptRef,
    pending: Rc<RefCell<Vec<RootRelease>>>,
}

impl Drop for RootInner {
    fn drop(&mut self) {
        if let Ok(mut queue) = self.pending.try_borrow_mut() {
            queue.push(RootRelease {
                root: self.token.root,
                generation: self.token.generation,
                vm_id: self.token.vm_id,
                unit_epoch: self.token.unit_epoch,
            });
        }
    }
}

/// 长期持有的脚本对象句柄：VM 根表里的对象 + 编译期类型 `T`。
///
/// - `T` 通常是 `#[rua::interface]` 定义的 trait，例如
///   `ScriptObject<dyn Interactable>`；
/// - `Clone` 只是共享同一个根，最后一个副本 `Drop` 时自动把根交还 VM；
/// - 句柄本身不存 `*mut Vm`，可以存进实体组件、场景表或任意 `'static` 结构；
/// - 真正调用方法时要 [`ScriptObject::bind`] 出一次临时 [`ScriptView`]，
///   或者走 [`Vm::call_script`] 按名调用。
///
/// 旧句柄不会误用同号槽：每次释放/复用都会递增 generation，`attach_unit`
/// 会替换 `unit_epoch` 并清空根表，不同 VM 的 `vm_id` 也不相同。
pub struct ScriptObject<T: ?Sized> {
    pub(crate) inner: Rc<RootInner>,
    _marker: PhantomData<*const T>,
}

impl<T: ?Sized> ScriptObject<T> {
    pub(crate) fn from_ref(
        token: ScriptRef,
        pending: Rc<RefCell<Vec<RootRelease>>>,
    ) -> Self {
        Self {
            inner: Rc::new(RootInner { token, pending }),
            _marker: PhantomData,
        }
    }

    pub(crate) fn token(&self) -> &ScriptRef {
        &self.inner.token
    }

    /// 根表槽位下标；只用于诊断。
    pub fn root_slot(&self) -> u32 {
        self.inner.token.root
    }

    /// 槽位代数；释放或复用后会变化。
    pub fn generation(&self) -> u32 {
        self.inner.token.generation
    }

    /// 在当前 `&mut Vm` 借用内取得临时类型化视图。
    ///
    /// 视图的生命周期绑定在这次借用上，不能保存到别处；调用仍走现有
    /// `call_nested`，所以宿主函数里的重入和以前一致。
    pub fn bind<'a>(&self, vm: &'a mut Vm) -> Result<ScriptView<'a, T>, RuaError> {
        let value = vm.resolve_script_ref(&self.inner.token)?;
        let unit = Arc::clone(&self.inner.token.unit);
        Ok(ScriptView::from_parts(vm, value, unit))
    }

    /// 丢掉接口类型标签，得到按方法名调用的 [`ScriptObject<Untyped>`]。
    ///
    /// 和原句柄共享同一个根；用于把已绑定的能力对象再交给事件订阅等
    /// "按名调用任意方法"的通用通道。
    pub fn untyped(&self) -> ScriptObject<Untyped> {
        ScriptObject {
            inner: Rc::clone(&self.inner),
            _marker: PhantomData,
        }
    }
}

impl<T: ?Sized> Clone for ScriptObject<T> {
    fn clone(&self) -> Self {
        Self {
            inner: Rc::clone(&self.inner),
            _marker: PhantomData,
        }
    }
}

impl<T: ?Sized> std::fmt::Debug for ScriptObject<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScriptObject")
            .field("root", &self.inner.token.root)
            .field("generation", &self.inner.token.generation)
            .field("vm_id", &self.inner.token.vm_id)
            .field("unit_epoch", &self.inner.token.unit_epoch)
            .finish()
    }
}

impl<T: ?Sized> PartialEq for ScriptObject<T> {
    fn eq(&self, other: &Self) -> bool {
        self.inner.token == other.inner.token
    }
}

impl<T: ?Sized> Eq for ScriptObject<T> {}

/// 长期持有的脚本函数/闭包句柄（`docs/97`）。
///
/// 和 [`ScriptObject<T>`] 共用 VM 根表，但只接受可调用值：普通函数值
/// `Value::Func` 或带捕获环境的闭包 `Value::Closure`。句柄不存 `*mut Vm`，
/// `Clone` 共享根、最后副本 `Drop` 自动释放；真正调用走
/// `Vm::call_callable(&mut vm, &callable, args)`。
pub struct ScriptCallable<A = Untyped, R = Untyped> {
    pub(crate) inner: Rc<RootInner>,
    _marker: PhantomData<fn(A) -> R>,
}

impl ScriptCallable<Untyped, Untyped> {
    pub(crate) fn from_ref(
        token: ScriptRef,
        pending: Rc<RefCell<Vec<RootRelease>>>,
    ) -> Self {
        Self {
            inner: Rc::new(RootInner { token, pending }),
            _marker: PhantomData,
        }
    }

    /// 给无类型句柄附上 Rust 侧的签名形状（由 `#[rua::func]` 生成）。
    ///
    /// 形状本身只用于脚本侧静态检查；实际参数个数在 pin 时由
    /// `Vm::pin_callable_with_arity` 校验。
    pub fn into_typed<A, R>(self) -> ScriptCallable<A, R> {
        ScriptCallable {
            inner: self.inner,
            _marker: PhantomData,
        }
    }
}

impl<A, R> ScriptCallable<A, R> {
    pub(crate) fn token(&self) -> &ScriptRef {
        &self.inner.token
    }

    /// 丢掉签名标签，得到无类型 [`ScriptCallable`]（和原句柄共享根）。
    pub fn untyped(&self) -> ScriptCallable<Untyped, Untyped> {
        ScriptCallable {
            inner: Rc::clone(&self.inner),
            _marker: PhantomData,
        }
    }

    /// 根表槽位下标；只用于诊断。
    pub fn root_slot(&self) -> u32 {
        self.inner.token.root
    }

    /// 槽位代数；释放或复用后会变化。
    pub fn generation(&self) -> u32 {
        self.inner.token.generation
    }
}

impl<A, R> Clone for ScriptCallable<A, R> {
    fn clone(&self) -> Self {
        Self {
            inner: Rc::clone(&self.inner),
            _marker: PhantomData,
        }
    }
}

impl<A, R> std::fmt::Debug for ScriptCallable<A, R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScriptCallable")
            .field("root", &self.inner.token.root)
            .field("generation", &self.inner.token.generation)
            .field("vm_id", &self.inner.token.vm_id)
            .field("unit_epoch", &self.inner.token.unit_epoch)
            .finish()
    }
}

impl<A, R> PartialEq for ScriptCallable<A, R> {
    fn eq(&self, other: &Self) -> bool {
        self.inner.token == other.inner.token
    }
}

impl<A, R> Eq for ScriptCallable<A, R> {}

/// 临时视图的公共实现：`RuaObj` 与 `ScriptView<'a, T>` 共用同一套
/// 方法解析 / 重入逻辑，避免两份实现悄悄分叉。
struct ViewCore {
    obj: Value,
    vm: *mut Vm,
    unit: Arc<Unit>,
    /// `方法名 → 函数下标`。适配器只活一次调用，解析一次就够 —— 这就是
    /// "per-adapter vtable"，不必给 descriptor 加槽位表。
    cache: RefCell<Vec<(String, usize)>>,
}

impl ViewCore {
    fn new(vm: &mut Vm, obj: Value) -> Result<Self, RuaError> {
        if !matches!(obj, Value::Object(_)) {
            return Err(RuaError::new(
                ErrorKind::TypeMismatch,
                format!("a trait argument must be an object, found {:?}", obj.kind()),
                Span::empty(),
            ));
        }
        let unit = vm.unit_arc().ok_or_else(|| {
            RuaError::new(
                ErrorKind::HostError,
                "the host never handed the artifact to the VM (`vm.attach_unit`), so the trait bridge cannot resolve methods"
                    .to_string(),
                Span::empty(),
            )
        })?;
        Ok(Self {
            obj,
            vm,
            unit,
            cache: RefCell::new(Vec::new()),
        })
    }

    /// 调脚本方法。第一个实参自动补接收者。
    fn call(&self, method: &str, args: Vec<Value>) -> Result<Value, RuaError> {
        let idx = self.resolve(method)?;
        // SAFETY：`&self` 期间不会造出第二个 `&mut Vm` —— `call` 是同步的，
        // 重入由 VM 的 `run_nested` 负责（它保留外层栈与帧）。
        let vm = unsafe { &mut *self.vm };
        let mut all = Vec::with_capacity(args.len() + 1);
        all.push(self.obj.clone());
        all.extend(args);
        vm.call_nested(&self.unit, idx, all)
    }

    /// 造一个字符串值（生成的方法体里给参数装箱用）。
    fn str_value(&self, s: &str) -> Value {
        // SAFETY：同上；只在构造实参时短暂借用。
        let vm = unsafe { &mut *self.vm };
        vm.host_string(s)
    }

    /// 取字符串实参（生成的方法体里给返回值拆箱用）。
    fn expect_text(&self, v: &Value) -> Option<String> {
        let vm = unsafe { &*self.vm };
        vm.host_text(v).map(str::to_string)
    }

    /// 造一个脚本侧的 `Result`（生成的方法体里打包 `Result` 实参 / 返回值用）。
    ///
    /// `Result` 是 VM 启动时注册的内建 enum（`std.result`），拿不到就说明宿主没装
    /// 标准库 —— 那时调这个方法本身就没有意义，直接 panic 比返回个 `None` 好定位。
    fn result_value(&self, ok: bool, payload: Value) -> Value {
        // SAFETY：只在构造实参时短暂借用，同 `str_value`。
        let vm = unsafe { &mut *self.vm };
        vm.make_enum("Result", if ok { "Ok" } else { "Err" }, Some(payload))
            .unwrap_or_else(|e| panic!("failed to build `Result` (did the host install `std.result`?): {e}"))
    }

    /// 读对象字段（生成的方法体里拆 `Result` 用）。
    fn field_of(&self, v: &Value, name: &str) -> Option<Value> {
        let vm = unsafe { &*self.vm };
        vm.get_field(v, name)
    }

    /// 宿主类型装箱（生成的方法体里传 `Point` 这种实参用）。
    ///
    /// `to_value` 要 `&mut Vm`，而 `impl` 里只有 `&self` —— 但视图手里本来就
    /// 存着 `vm` 指针（`str_value` 同一条路），所以这层限制不存在。
    fn pack_of<T: RuaTy>(&self, v: &T) -> Value {
        // SAFETY：构造实参时短暂借用，重入交给 VM 的 `run_nested`。
        let vm = unsafe { &mut *self.vm };
        T::to_value(v, vm).unwrap_or_else(|e| panic!("failed to box the host type: {e}"))
    }

    /// 宿主类型拆箱（生成的方法体里收 `Point` 这种返回值用）。
    fn unpack_of<T: RuaTy>(&self, v: &Value) -> T {
        // SAFETY：同上，只读借用。
        let vm = unsafe { &*self.vm };
        T::from_value(vm, v).unwrap_or_else(|e| panic!("failed to unbox the host type: {e}"))
    }

    /// 按名解析方法下标：先查缓存，再走 descriptor 的方法表。
    fn resolve(&self, method: &str) -> Result<usize, RuaError> {
        if let Some((_, i)) = self.cache.borrow().iter().find(|(n, _)| n == method) {
            return Ok(*i);
        }
        // SAFETY：只读借用，解析期间不重入。
        let vm = unsafe { &*self.vm };
        let desc = vm.object_descriptor(&self.obj).ok_or_else(|| {
            RuaError::new(
                ErrorKind::StaleObject,
                "object is stale (did a hot reload change the layout?)".to_string(),
                Span::empty(),
            )
        })?;
        let md = desc
            .methods
            .iter()
            .find(|m| m.has_self && self.unit.symbol(m.name) == method)
            .ok_or_else(|| {
                RuaError::new(
                    ErrorKind::TraitNotImplemented,
                    format!(
                        "`{}` declares the trait but has no method `{method}` — the compile-time impl completeness check missed it",
                        self.unit.symbol(desc.name)
                    ),
                    Span::empty(),
                )
            })?;
        let idx = md.func.0 as usize;
        self.cache
            .borrow_mut()
            .push((method.to_string(), idx));
        Ok(idx)
    }
}

/// 一个脚本对象，包成 Rust 侧可调用的临时形状。
///
/// **临时视图**：内部的 `*mut Vm` 只保证在创建它的那次宿主调用里有效，
/// 不能存进全局、不能跨线程、不能跨两次 `vm.call`。需要长期保存时使用
/// [`ScriptObject<T>`]，调用时用 [`ScriptObject::bind`] 取得 [`ScriptView`]。
pub struct RuaObj {
    core: ViewCore,
}

impl RuaObj {
    /// 只接受对象。不是对象就是调用点类型错了，编译期该拦住。
    ///
    /// 这个构造器只供 `#[rua::func]` 宏和 [`Vm::call_script`] 造临时视图用；
    /// 返回值不能越过创建它的宿主调用保存。
    #[doc(hidden)]
    pub fn new(vm: &mut Vm, obj: Value) -> Result<Self, RuaError> {
        Ok(Self {
            core: ViewCore::new(vm, obj)?,
        })
    }

    /// 调脚本方法。第一个实参自动补接收者。
    pub fn call(&self, method: &str, args: Vec<Value>) -> Result<Value, RuaError> {
        self.core.call(method, args)
    }

    /// 造一个字符串值（生成的方法体里给参数装箱用）。
    pub fn str_value(&self, s: &str) -> Value {
        self.core.str_value(s)
    }

    /// 取字符串实参（生成的方法体里给返回值拆箱用）。
    pub fn expect_text(&self, v: &Value) -> Option<String> {
        self.core.expect_text(v)
    }

    /// 造一个脚本侧的 `Result`（生成的方法体里打包 `Result` 实参 / 返回值用）。
    pub fn result_value(&self, ok: bool, payload: Value) -> Value {
        self.core.result_value(ok, payload)
    }

    /// 读对象字段（生成的方法体里拆 `Result` 用）。
    pub fn field_of(&self, v: &Value, name: &str) -> Option<Value> {
        self.core.field_of(v, name)
    }

    /// 宿主类型装箱（生成的方法体里传 `Point` 这种实参用）。
    pub fn pack_of<T: RuaTy>(&self, v: &T) -> Value {
        self.core.pack_of(v)
    }

    /// 宿主类型拆箱（生成的方法体里收 `Point` 这种返回值用）。
    pub fn unpack_of<T: RuaTy>(&self, v: &Value) -> T {
        self.core.unpack_of(v)
    }
}

/// 一次 `&mut Vm` 借用内的**类型化临时视图**。
///
/// `T` 是 `#[rua::interface]` 定义的 trait，例如 `ScriptView<'_, dyn Interactable>`。
/// 视图通过 `Deref` 复用 [`RuaObj`] 上生成的 trait 实现，所以 `view.bump(..)`
/// 是普通方法调用而不是字符串派发；生命周期 `'a` 把它钉在本次 `&mut Vm`
/// 借用上，不能存进全局、不能跨调用。
pub struct ScriptView<'a, T: ?Sized> {
    view: RuaObj,
    _marker: PhantomData<(&'a mut Vm, *const T)>,
}

impl<'a, T: ?Sized + RuaInterface> ScriptView<'a, T> {
    /// 把一个脚本对象包装成类型化临时视图，并在入口处核对接口实现。
    ///
    /// 脚本侧静态检查已经拦过一次，这里再拦 `any` 绕过的情况。
    #[doc(hidden)]
    pub fn new(vm: &'a mut Vm, obj: Value) -> Result<Self, RuaError> {
        vm.check_object_trait(&obj, T::SCRIPT_NAME)?;
        Ok(Self {
            view: RuaObj::new(vm, obj)?,
            _marker: PhantomData,
        })
    }
}

impl<'a, T: ?Sized> ScriptView<'a, T> {
    fn from_parts(vm: &'a mut Vm, obj: Value, unit: Arc<Unit>) -> Self {
        Self {
            view: RuaObj {
                core: ViewCore {
                    obj,
                    vm: vm as *mut Vm,
                    unit,
                    cache: RefCell::new(Vec::new()),
                },
            },
            _marker: PhantomData,
        }
    }
}

impl<'a, T: ?Sized> std::ops::Deref for ScriptView<'a, T> {
    type Target = RuaObj;

    fn deref(&self) -> &RuaObj {
        &self.view
    }
}

impl<'a, T: ?Sized> std::ops::DerefMut for ScriptView<'a, T> {
    fn deref_mut(&mut self) -> &mut RuaObj {
        &mut self.view
    }
}

impl<'a, T: ?Sized> std::fmt::Debug for ScriptView<'a, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScriptView")
            .field("kind", &self.view.core.obj.kind())
            .finish()
    }
}

/// 给 `#[rua::func]` 宏拆 `ScriptObject<dyn Trait>` 实参用：
/// 校验接口实现并把对象放进 VM 根表，返回带类型的长期句柄。
pub fn pin_script_object<T: ?Sized + RuaInterface>(
    vm: &mut Vm,
    value: Value,
) -> Result<ScriptObject<T>, RuaError> {
    vm.pin_object_as::<T>(value)
}

// ---------------------------------------------------------------------------
// 标准容器的映射
// ---------------------------------------------------------------------------

// 这几个 impl 是"容器字段"的全部秘密：`#[rua::ty]` 生成的代码只有一句
// `<字段类型 as RuaTy>::to_value`，所以一个 Rust 类型能不能进脚本，答案就在
// "有没有这个 impl"。宏对字段位置的标量仍走直连（`Value::Int(x)`，少一次
// 间接调用），这几个 impl 只为"标量被容器包起来"时用 —— `Vec<i64>` 要
// `i64: RuaTy` 才成立，`Vec<Item>` 靠 `Item` 自己的 impl，递归自动铺开。

impl RuaTy for i64 {
    const NAME: &'static str = "int";

    fn to_value(&self, _vm: &mut Vm) -> Result<Value, RuaError> {
        Ok(Value::Int(*self))
    }

    fn from_value(_vm: &Vm, v: &Value) -> Result<Self, RuaError> {
        match v {
            Value::Int(i) => Ok(*i),
            other => Err(RuaError::new(
                ErrorKind::TypeMismatch,
                format!("expected int, found {:?}", other.kind()),
                Span::empty(),
            )),
        }
    }
}

impl RuaTy for f64 {
    const NAME: &'static str = "float";

    fn to_value(&self, _vm: &mut Vm) -> Result<Value, RuaError> {
        Ok(Value::Float(*self))
    }

    fn from_value(_vm: &Vm, v: &Value) -> Result<Self, RuaError> {
        match v {
            Value::Float(f) => Ok(*f),
            other => Err(RuaError::new(
                ErrorKind::TypeMismatch,
                format!("expected float, found {:?}", other.kind()),
                Span::empty(),
            )),
        }
    }
}

impl RuaTy for bool {
    const NAME: &'static str = "bool";

    fn to_value(&self, _vm: &mut Vm) -> Result<Value, RuaError> {
        Ok(Value::Bool(*self))
    }

    fn from_value(_vm: &Vm, v: &Value) -> Result<Self, RuaError> {
        match v {
            Value::Bool(b) => Ok(*b),
            other => Err(RuaError::new(
                ErrorKind::TypeMismatch,
                format!("expected bool, found {:?}", other.kind()),
                Span::empty(),
            )),
        }
    }
}

impl RuaTy for String {
    const NAME: &'static str = "string";

    fn to_value(&self, vm: &mut Vm) -> Result<Value, RuaError> {
        Ok(vm.host_string(self))
    }

    fn from_value(vm: &Vm, v: &Value) -> Result<Self, RuaError> {
        vm.host_text(v).map(str::to_string).ok_or_else(|| {
            RuaError::new(
                ErrorKind::TypeMismatch,
                format!("expected string, found {:?}", v.kind()),
                Span::empty(),
            )
        })
    }
}

/// `Option<T>` 落到 `Value::None` / 内层值。容器里带可空字段靠它
/// （`Vec<Item?>` → `array<Item?>`）。
impl<T: RuaTy> RuaTy for Option<T> {
    /// 可空不进名字：脚本侧的可空位挂在使用处（`Item?`），不在类型名里。
    const NAME: &'static str = "any";

    fn to_value(&self, vm: &mut Vm) -> Result<Value, RuaError> {
        match self {
            Some(x) => x.to_value(vm),
            None => Ok(Value::None),
        }
    }

    fn from_value(vm: &Vm, v: &Value) -> Result<Self, RuaError> {
        match v {
            Value::None => Ok(None),
            x => Ok(Some(T::from_value(vm, x)?)),
        }
    }
}

impl<T: RuaTy> RuaTy for Vec<T> {
    /// 元素类型不进名字：脚本侧 `array<Point>` 与 `array<int>` 是同一个 `array`，
    /// 元素类型由分析器的字段表守着（`declare_struct` 的类型串）。
    const NAME: &'static str = "array";

    fn to_value(&self, vm: &mut Vm) -> Result<Value, RuaError> {
        let mut items = Vec::with_capacity(self.len());
        for x in self {
            items.push(x.to_value(vm)?);
        }
        Ok(vm.host_array(items))
    }

    fn from_value(vm: &Vm, v: &Value) -> Result<Self, RuaError> {
        let items = vm.host_array_get(v).ok_or_else(|| {
            RuaError::new(
                ErrorKind::TypeMismatch,
                format!("expected array, found {:?}", v.kind()),
                Span::empty(),
            )
        })?;
        let mut out = Vec::with_capacity(items.len());
        for x in items {
            out.push(T::from_value(vm, x)?);
        }
        Ok(out)
    }
}

impl<T: RuaTy> RuaTy for std::collections::HashMap<String, T> {
    /// 脚本 dict 的键只有 `string`，所以键类型写死在 impl 上 —— `HashMap<i64, _>`
    /// 压根没有实现，编译期就过不去，不用等到运行期才发现键塞不进去。
    const NAME: &'static str = "dict";

    fn to_value(&self, vm: &mut Vm) -> Result<Value, RuaError> {
        let mut entries = Vec::with_capacity(self.len());
        for (k, v) in self {
            entries.push((k.clone(), v.to_value(vm)?));
        }
        vm.host_dict(entries)
    }

    fn from_value(vm: &Vm, v: &Value) -> Result<Self, RuaError> {
        let d = vm.host_dict_get(v).ok_or_else(|| {
            RuaError::new(
                ErrorKind::TypeMismatch,
                format!("expected dict, found {:?}", v.kind()),
                Span::empty(),
            )
        })?;
        let mut out = std::collections::HashMap::with_capacity(d.len());
        for (k, v) in d.iter() {
            let key = vm.host_text(k).ok_or_else(|| {
                RuaError::new(
                    ErrorKind::TypeMismatch,
                    "a dict key is not a string".to_string(),
                    Span::empty(),
                )
            })?;
            out.insert(key.to_string(), T::from_value(vm, v)?);
        }
        Ok(out)
    }
}

impl<T: RuaTy> RuaTy for std::collections::BTreeMap<String, T> {
    /// 和 `HashMap` 同一套映射，只是脚本侧看不到顺序差 —— dict 的迭代顺序由
    /// 脚本侧自己决定，回填时 `BTreeMap` 会重新排序。
    const NAME: &'static str = "dict";

    fn to_value(&self, vm: &mut Vm) -> Result<Value, RuaError> {
        let mut entries = Vec::with_capacity(self.len());
        for (k, v) in self {
            entries.push((k.clone(), v.to_value(vm)?));
        }
        vm.host_dict(entries)
    }

    fn from_value(vm: &Vm, v: &Value) -> Result<Self, RuaError> {
        let d = vm.host_dict_get(v).ok_or_else(|| {
            RuaError::new(
                ErrorKind::TypeMismatch,
                format!("expected dict, found {:?}", v.kind()),
                Span::empty(),
            )
        })?;
        let mut out = std::collections::BTreeMap::new();
        for (k, v) in d.iter() {
            let key = vm.host_text(k).ok_or_else(|| {
                RuaError::new(
                    ErrorKind::TypeMismatch,
                    "a dict key is not a string".to_string(),
                    Span::empty(),
                )
            })?;
            out.insert(key.to_string(), T::from_value(vm, v)?);
        }
        Ok(out)
    }
}
