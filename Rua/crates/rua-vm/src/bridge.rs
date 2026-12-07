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
    /// 脚本侧类型名。`.ruai` 里的 `struct` 声明必须用同一个名字。
    const NAME: &'static str;

    /// 按字段拷成一个脚本 `struct` 值。
    fn to_value(&self, vm: &mut Vm) -> Result<Value, RuaError>;

    /// 从脚本对象拷回来。字段缺失或类型不对就报错。
    fn from_value(vm: &Vm, v: &Value) -> Result<Self, RuaError>;
}

/// 一个脚本对象，包成 Rust 侧可调用的形状。
pub struct RuaObj {
    obj: Value,
    vm: *mut Vm,
    unit: Arc<Unit>,
    /// `方法名 → 函数下标`。适配器只活一次调用，解析一次就够 —— 这就是
    /// "per-adapter vtable"，不必给 descriptor 加槽位表。
    cache: RefCell<Vec<(String, usize)>>,
}

impl RuaObj {
    /// 只接受对象。不是对象就是调用点类型错了，编译期该拦住。
    pub fn new(vm: &mut Vm, obj: Value) -> Result<Self, RuaError> {
        if !matches!(obj, Value::Object(_)) {
            return Err(RuaError::new(
                ErrorKind::TypeMismatch,
                format!("trait 参数需要对象，拿到 {:?}", obj.kind()),
                Span::empty(),
            ));
        }
        let unit = vm.unit_arc().ok_or_else(|| {
            RuaError::new(
                ErrorKind::HostError,
                "宿主没有把编译产物交给 VM（`vm.attach_unit`），trait 桥无法解析方法"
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
    pub fn call(&self, method: &str, args: Vec<Value>) -> Result<Value, RuaError> {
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
    pub fn str_value(&self, s: &str) -> Value {
        // SAFETY：同上；只在构造实参时短暂借用。
        let vm = unsafe { &mut *self.vm };
        vm.host_string(s)
    }

    /// 取字符串实参（生成的方法体里给返回值拆箱用）。
    pub fn expect_text(&self, v: &Value) -> Option<String> {
        let vm = unsafe { &*self.vm };
        vm.host_text(v).map(str::to_string)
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
                "对象已失效（热重载换了布局？）".to_string(),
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
                        "`{}` 声明了 trait，但没有方法 `{method}` —— 编译期的 impl 完整性检查漏了",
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
