//! 值的表示。
//!
//! `Value` 的尺寸（16 字节）是全项目最底层的约定：寄存器槽位宽度、栈帧大小、
//! 缓存行为全部依赖它。测试里钉死，改动必须是一次显式的架构变更。

use core::fmt;

/// arena 引用：低 32 位索引 + 高 8 位代际位。
///
/// 不存裸指针，原因见设计文档 §4.3：代际位用于检测悬垂，且便于将来压缩。
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct GcRef(u64);

impl GcRef {
    pub const fn new(index: u32, generation: u8) -> Self {
        Self(((generation as u64) << 32) | index as u64)
    }

    pub const fn index(self) -> u32 {
        self.0 as u32
    }

    pub const fn generation(self) -> u8 {
        (self.0 >> 32) as u8
    }
}

impl fmt::Debug for GcRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{}(g{})", self.index(), self.generation())
    }
}

/// 函数表下标。
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct FuncRef(pub u32);

/// 类型编号，与 `ClassDescriptor::type_id` 同一编号空间。
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct TypeId(pub u32);

/// 值的粗粒度分类（u8）。
///
/// 判别编号是**约定的一部分**：指令分派、profile 槽、GC 扫描都按这些数字归类，
/// 不要重排。堆对象的具体类型不在这里，走 `ClassDescriptor::type_id`。
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Kind {
    None = 0,
    Bool = 1,
    Int = 2,
    Float = 3,
    Number = 4,
    Str = 5,
    Array = 6,
    Dict = 7,
    Object = 8,
    Func = 9,
    Type = 10,
    Future = 11,
}

impl Kind {
    /// 从判别编号还原。用于 profile 旁表的解码与诊断输出。
    pub const fn from_u8(v: u8) -> Option<Kind> {
        Some(match v {
            0 => Kind::None,
            1 => Kind::Bool,
            2 => Kind::Int,
            3 => Kind::Float,
            4 => Kind::Number,
            5 => Kind::Str,
            6 => Kind::Array,
            7 => Kind::Dict,
            8 => Kind::Object,
            9 => Kind::Func,
            10 => Kind::Type,
            11 => Kind::Future,
            _ => return None,
        })
    }

    /// 是否是需要 GC 管理的堆对象分类。
    pub const fn is_heap(self) -> bool {
        matches!(
            self,
            Kind::Str | Kind::Array | Kind::Dict | Kind::Object | Kind::Future
        )
    }
}

#[derive(Clone, Debug)]
pub enum Value {
    None,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(GcRef),
    Array(GcRef),
    Dict(GcRef),
    Object(GcRef),
    Func(FuncRef),
    Type(TypeId),
    /// 预留：v1 不实现 async，但值分类先占位，避免以后重排编号。
    Future(GcRef),
}

impl Value {
    pub const NONE: Value = Value::None;

    pub fn kind(&self) -> Kind {
        match self {
            Value::None => Kind::None,
            Value::Bool(_) => Kind::Bool,
            Value::Int(_) => Kind::Int,
            Value::Float(_) => Kind::Float,
            Value::Str(_) => Kind::Str,
            Value::Array(_) => Kind::Array,
            Value::Dict(_) => Kind::Dict,
            Value::Object(_) => Kind::Object,
            Value::Func(_) => Kind::Func,
            Value::Type(_) => Kind::Type,
            Value::Future(_) => Kind::Future,
        }
    }

    pub fn is_none(&self) -> bool {
        matches!(self, Value::None)
    }

    /// 取出堆引用；非堆值返回 `None`。
    pub fn gc_ref(&self) -> Option<GcRef> {
        match self {
            Value::Str(r)
            | Value::Array(r)
            | Value::Dict(r)
            | Value::Object(r)
            | Value::Future(r) => Some(*r),
            _ => None,
        }
    }
}

/// 数字字面量的默认类型：整数字面量一律 `int`，小数字面量一律 `float`。
/// 这不是"类型推导"，是语法层就能定的事实（设计文档 §11.1）。
impl Value {
    pub fn as_int(&self) -> Option<i64> {
        match self {
            Value::Int(v) => Some(*v),
            _ => None,
        }
    }

    pub fn as_float(&self) -> Option<f64> {
        match self {
            Value::Float(v) => Some(*v),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn value_is_16_bytes() {
        assert_eq!(core::mem::size_of::<Value>(), 16);
    }

    #[test]
    fn kind_numbers_are_stable() {
        assert_eq!(Kind::None as u8, 0);
        assert_eq!(Kind::Int as u8, 2);
        assert_eq!(Kind::Type as u8, 10);
        assert_eq!(Kind::Future as u8, 11);
    }

    #[test]
    fn gcref_packs_index_and_generation() {
        let r = GcRef::new(7, 3);
        assert_eq!(r.index(), 7);
        assert_eq!(r.generation(), 3);
    }
}
