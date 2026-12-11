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
    /// 宿主句柄（`#[rua::handle]`）：对象在宿主那边，脚本只拿一个 `GcRef`。
    ///
    /// **没有字段，也不能被构造**（`Chunk { … }` 在静态检查阶段就报"不是 struct"）。
    /// 它进 `Unit.types` 只为一件事：`as Chunk` 需要一个运行期能比的类型号 ——
    /// `Value::Host` 本身不带编号，靠槽里的类型名回查。
    Handle,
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

/// 一个 enum 变体的名字与 tag。
///
/// 编译期构造变体时 tag 是常量（见 `emit` 的 `variant_tuple`），运行期**看不到**它。
/// 宿主想在脚本里造一个 `Err("...")`，就得有地方把名字翻成 tag —— 这就是它。
/// 顺序与 `EnumInfo.variants` 一致，但真正的 tag 以 `tag` 字段为准（不是下标）。
#[derive(Debug)]
pub struct VariantDesc {
    pub name: SymbolId,
    pub tag: u32,
}

/// `impl Trait for Type` 的一条记录。///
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
    /// enum 的变体表；`struct` 是空的。
    pub variants: &'static [VariantDesc],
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

    /// 按名字找变体的 tag（宿主造 enum 值用）。
    pub fn variant_tag(&self, name: &str, names: impl Fn(SymbolId) -> &'static str) -> Option<u32> {
        self.variants
            .iter()
            .find(|v| names(v.name) == name)
            .map(|v| v.tag)
    }

    pub fn implements(&self, trait_sym: SymbolId) -> bool {
        self.trait_impl(trait_sym).is_some()
    }
}

/// 一条内建 trait 的契约：名字、约定方法名、形状。
///
/// **为什么放在 `rua-core`**：这张表有两个消费者，而它们不能互相依赖 ——
/// `rua-analysis` 用它做 `impl` 的完整性检查，`rua-vm` 用它让 `has` 认得
/// 结构化实现。放在 core 里，两边读同一份，不会各说各话。
///
/// `syntactic` 标记"语法结构会不会自己去调这个方法"：`+` 按名字找 `add`、
/// `for` 按名字找 `next`、`print` 按名字找 `fmt`。这些结构**不看 trait 声明**，
/// 所以 `has Add` 也必须认方法表，否则同一个类型在 `+` 上能算、在 `has Add`
/// 上是假 —— 同一件事两个答案（ADR-034）。
///
/// `Drop` / `Debug` 不在 `syntactic` 里：没有语法结构会隐式调它们，`has Drop`
/// 若也因为"恰好有个叫 drop 的方法"而为真，那就是在说假话。
#[derive(Clone, Copy, Debug)]
pub struct BuiltinTrait {
    pub name: &'static str,
    pub method: &'static str,
    /// 方法除 `self` 之外的参数个数。
    pub arity: usize,
    /// 返回类型名；`None` 表示不检查（`Iterator::next` 的 `T?` 表达不了）。
    pub ret: Option<&'static str>,
    pub syntactic: bool,
}

pub const BUILTIN_TRAITS: &[BuiltinTrait] = &[
    BuiltinTrait { name: "Display", method: "fmt", arity: 0, ret: Some("string"), syntactic: true },
    BuiltinTrait { name: "Debug", method: "debug", arity: 0, ret: Some("string"), syntactic: false },
    BuiltinTrait { name: "Drop", method: "drop", arity: 0, ret: None, syntactic: false },
    BuiltinTrait { name: "Add", method: "add", arity: 1, ret: None, syntactic: true },
    BuiltinTrait { name: "Sub", method: "sub", arity: 1, ret: None, syntactic: true },
    BuiltinTrait { name: "Mul", method: "mul", arity: 1, ret: None, syntactic: true },
    BuiltinTrait { name: "Div", method: "div", arity: 1, ret: None, syntactic: true },
    BuiltinTrait { name: "Rem", method: "rem", arity: 1, ret: None, syntactic: true },
    BuiltinTrait { name: "Neg", method: "neg", arity: 0, ret: None, syntactic: false },
    // `==` / `!=` 走 `eq`，`<` `<=` `>` `>=` 走 `cmp`（-1/0/1）
    BuiltinTrait { name: "Eq", method: "eq", arity: 1, ret: Some("bool"), syntactic: true },
    BuiltinTrait { name: "Ord", method: "cmp", arity: 1, ret: Some("int"), syntactic: true },
    // `for` 认 `next`（ADR-027）。`T?` 的形状由 `for` 自己检查，这张表只管"有没有"。
    BuiltinTrait { name: "Iterator", method: "next", arity: 0, ret: None, syntactic: true },
];

/// 按名字（全名或末段）查内建 trait。
pub fn builtin_trait(name: &str) -> Option<&'static BuiltinTrait> {
    let short = name.rsplit("::").next().unwrap_or(name);
    BUILTIN_TRAITS.iter().find(|t| t.name == short)
}

