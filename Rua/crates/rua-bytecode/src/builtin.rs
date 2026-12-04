//! 内建函数（宿主用 Rust 写的、不占函数表的那几个）。
//!
//! 编码方式：`Call` 的 `aux` 最高位为 1 时表示内建，低 31 位是编号；
//! 最高位为 0 时 `aux` 就是 `Unit::functions` 的下标。
//!
//! 为什么挤在 `aux` 里而不是加一张表：`Call` 是热指令，多一次间接查表
//! 就要在解释器主循环里多一个分支；`aux` 的高位本来就空着（函数表不可能有
//! 20 亿个函数）。

use crate::instr::Instr;
use crate::op::Op;

pub const BUILTIN_BIT: u32 = 0x8000_0000;

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Builtin {
    /// `print(value)` —— 语言级内建，裸名调用。
    Print = 0,
    /// `reflect.type_of(v) -> type`。v1 只认对象。
    ReflectTypeOf = 1,
    /// `reflect.name(t) -> string`
    ReflectName = 2,
    /// `reflect.fields(t) -> [string]`
    ReflectFields = 3,
    /// `reflect.get(v, name) -> Value`（缺字段返回 `None`，v 不是对象报错）
    ReflectGet = 4,
    /// `to_string(v) -> string` —— 和 `print` 用同一套渲染。
    ToStr = 5,
    /// `Ok(v)` —— 成功结果（ADR-007 §4）。
    OkVal = 6,
    /// `Err(e)` —— 失败结果，`e` 是任意值（通常是字符串）。
    ErrVal = 7,
    /// `Some(v)` —— 编译期折叠成 `v`，只为 `match` 读起来对称。
    SomeVal = 8,
    /// `to_int(v)` —— 数值转整数：`Float` 截断向零，`Int` 原样（ADR-015）。
    ///
    /// 和 `as` 的分工：`as` 是**断言**（不改值，不符就 panic），
    /// `to_int` 是**转换**（改值）。两个语义分开，读代码时不用回看静态类型。
    ToIntVal = 9,
    /// `to_float(v)` —— 数值转浮点：`Int` 精确提升，`Float` 原样。
    ToFloatVal = 10,
    /// `reflect.implements(v, "Trait") -> bool`。v 不是对象时返回 false。
    ///
    /// `x has Shape` 编译成它的调用 + 一句 `Panic` —— 断言和查询同一份实现，
    /// 不会出现"断言说实现了、查询说没有"。
    Implements = 11,
}

impl Builtin {
    pub fn from_index(i: u32) -> Option<Self> {
        match i {
            0 => Some(Self::Print),
            1 => Some(Self::ReflectTypeOf),
            2 => Some(Self::ReflectName),
            3 => Some(Self::ReflectFields),
            4 => Some(Self::ReflectGet),
            5 => Some(Self::ToStr),
            6 => Some(Self::OkVal),
            7 => Some(Self::ErrVal),
            8 => Some(Self::SomeVal),
            9 => Some(Self::ToIntVal),
            10 => Some(Self::ToFloatVal),
            11 => Some(Self::Implements),
            _ => None,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Print => "print",
            Self::ReflectTypeOf => "reflect.type_of",
            Self::ReflectName => "reflect.name",
            Self::ReflectFields => "reflect.fields",
            Self::ReflectGet => "reflect.get",
            Self::ToStr => "to_string",
            Self::OkVal => "Ok",
            Self::ErrVal => "Err",
            Self::SomeVal => "Some",
            Self::ToIntVal => "to_int",
            Self::ToFloatVal => "to_float",
            Self::Implements => "reflect.implements",
        }
    }

    /// 按裸名找内建。编译器用它把 `print(...)` 编译成内建调用。
    pub fn by_name(name: &str) -> Option<Self> {
        match name {
            "print" => Some(Self::Print),
            "to_string" => Some(Self::ToStr),
            "Ok" => Some(Self::OkVal),
            "Err" => Some(Self::ErrVal),
            "Some" => Some(Self::SomeVal),
            "to_int" => Some(Self::ToIntVal),
            "to_float" => Some(Self::ToFloatVal),
            _ => None,
        }
    }

    /// 按**路径**找内建：`reflect.name` 与 `std::reflect::name` 是同一个。
    ///
    /// 只认这两段/三段，别的一律 `None` —— 用户自己写个叫 `reflect` 的模块
    /// 也不会被这里抢走（`std` 是保留命名空间，`reflect` 挂在它下面）。
    pub fn by_path(segments: &[String]) -> Option<Self> {
        let tail = match segments {
            [m, _] if m == "reflect" => segments,
            [p, m, _] if p == "std" && m == "reflect" => &segments[1..],
            _ => return None,
        };
        match tail[1].as_str() {
            "type_of" => Some(Self::ReflectTypeOf),
            "name" => Some(Self::ReflectName),
            "fields" => Some(Self::ReflectFields),
            "get" => Some(Self::ReflectGet),
            "implements" => Some(Self::Implements),
            _ => None,
        }
    }

    /// 参数个数。
    pub const fn arity(self) -> u8 {
        match self {
            Self::Print => 1,
            Self::ReflectTypeOf | Self::ReflectName | Self::ReflectFields => 1,
            Self::ReflectGet | Self::Implements => 2,
            Self::ToStr => 1,
            Self::OkVal | Self::ErrVal | Self::SomeVal => 1,
            Self::ToIntVal | Self::ToFloatVal => 1,
        }
    }
}

/// 构造一条"调用内建函数"的 `Call`。
pub fn call_builtin(dst: u8, argc: u8, b: Builtin) -> Instr {
    Instr::new(Op::Call, dst, argc, 0, BUILTIN_BIT | b as u32)
}

/// 判定 + 拆解 `Call` 的 `aux`。
pub fn decode_callee(aux: u32) -> (bool, u32) {
    (aux & BUILTIN_BIT != 0, aux & !BUILTIN_BIT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_bit_roundtrips() {
        let i = call_builtin(3, 1, Builtin::Print);
        assert_eq!(i.op, Op::Call);
        let (is_builtin, idx) = decode_callee(i.aux);
        assert!(is_builtin);
        assert_eq!(Builtin::from_index(idx), Some(Builtin::Print));
    }

    #[test]
    fn plain_function_index_is_not_builtin() {
        let (is_builtin, idx) = decode_callee(7);
        assert!(!is_builtin);
        assert_eq!(idx, 7);
    }
}
