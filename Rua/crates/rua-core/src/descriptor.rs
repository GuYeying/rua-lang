//! 类型描述表。
//!
//! descriptor 的生命周期是**进程级**：模块卸载不释放它。这是热重载能工作的前提
//! （设计文档 §6.5）：旧对象始终能通过 descriptor 解释自己的字段布局。

use crate::span::{ModuleId, SymbolId};
use crate::value::{FuncRef, Kind, TypeId};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TypeKind {
    /// 用户 `struct`。
    Struct,
    /// 用户 `enum`。
    ///
    /// 值的表示和外层与 struct 完全一样（对象头 + 字段区），区别只在**字段布局是
    /// 由变体决定的**：`$tag` 恒在 `offset 0`，载荷字段排在它后面。
    /// 单独一个种类，是为了让 `reflect`、穷尽检查、将来的 AOT 拆箱能一眼分辨
    /// "这个类型的字段集合是开放的（struct）还是封闭的（enum 的变体表）"。
    Enum,
    /// `trait` 声明本身也是一等类型值。
    Trait,
    /// 内建类型（int / string / array …）。
    Builtin,
}

/// 字段描述。`offset` 是相对字段区起点的字节偏移。
#[derive(Debug)]
pub struct FieldDesc {
    pub name: SymbolId,
    pub offset: u32,
    pub kind: Kind,
}

/// 方法描述。`name` 只用于诊断与 `reflect`。
#[derive(Debug)]
pub struct MethodDesc {
    pub name: SymbolId,
    pub func: FuncRef,
    /// 这个方法要不要接收者。
    ///
    /// 动态分派（`CallMethodDyn`）只能调带 `self` 的方法 —— 关联函数没有接收者，
    /// 走动态调用点就是把第一个参数当成了接收者，必须报错而不是猜。
    pub has_self: bool,
}

/// `impl Trait for Type` 的一条记录。
///
/// 只记 trait 名，不记方法表 —— 动态分派走 `CallMethodDyn` 的按名线性找
/// （ADR-005），vtbl 从来不需要。早先预留的 `vtbl` 字段是空承诺，已删。
#[derive(Debug)]
pub struct TraitImpl {
    /// trait 名在 `Unit.symbols` 里的下标。trait 不是类型，没有 `TypeId`。
    pub trait_sym: SymbolId,
}

/// GC 扫描信息。`ref_slots` 是引用类型字段的相对偏移表。
#[derive(Debug)]
pub struct GcLayout {
    /// 是否可能成环 → 是否进环检测链表。只有 true 的类型参与 tracing。
    pub may_cycle: bool,
    pub ref_slots: &'static [u32],
}

#[derive(Debug)]
pub struct ClassDescriptor {
    pub type_id: TypeId,
    pub kind: TypeKind,
    pub name: SymbolId,
    /// 字段区字节数。
    pub size: u32,
    /// 字段名 + 顺序 + 类型的哈希。热重载时比形状，不符则旧对象报 `StaleObject`。
    pub layout_hash: u64,
    pub module: ModuleId,
    pub fields: &'static [FieldDesc],
    pub methods: &'static [MethodDesc],
    pub traits: &'static [TraitImpl],
    pub gc_layout: GcLayout,
    /// `Drop::drop` 的实现；None 表示无 finalizer。
    pub finalizer: Option<FuncRef>,
}

impl ClassDescriptor {
    pub fn field(&self, name: SymbolId) -> Option<&FieldDesc> {
        self.fields.iter().find(|f| f.name == name)
    }

    pub fn trait_impl(&self, trait_sym: SymbolId) -> Option<&TraitImpl> {
        self.traits.iter().find(|t| t.trait_sym == trait_sym)
    }

    pub fn implements(&self, trait_sym: SymbolId) -> bool {
        self.trait_impl(trait_sym).is_some()
    }
}
