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
    /// `to_int(v)` —— 数值转整数：`Float` 截断向零，`Int` 原样（ADR-015）。
    ///
    /// 和 `as` 的分工：`as` 是**断言**（不改值，不符就 panic），
    /// `to_int` 是**转换**（改值）。两个语义分开，读代码时不用回看静态类型。
    ToIntVal = 6,
    /// `to_float(v)` —— 数值转浮点：`Int` 精确提升，`Float` 原样。
    ToFloatVal = 7,
    /// `Implements(v, "Trait") -> bool`。v 不是对象时返回 false。
    ///
    /// **只由编译器生成**，用户写不出来（ADR-027 删了 `reflect::implements`）：
    /// `x has Shape` 与 `match v { dyn Shape => .. }` 都编成它的调用，
    /// 判据只有一份实现 —— 不会出现"断言说实现了、模式说没有"。
    Implements = 8,
}

// `Ok` / `Err` 曾经在这里（`OkVal` / `ErrVal`，构造 `#{ ok, value }`）。
// ADR-028 第 5 步之后它们是 `Result` 的变体，由 emit 直接拼 `Object` +
// `$tag`（和 `Result::Ok(v)` 同一条路），不再占内建编号。

impl Builtin {
    pub fn from_index(i: u32) -> Option<Self> {
        match i {
            0 => Some(Self::Print),
            1 => Some(Self::ReflectTypeOf),
            2 => Some(Self::ReflectName),
            3 => Some(Self::ReflectFields),
            4 => Some(Self::ReflectGet),
            5 => Some(Self::ToStr),
            6 => Some(Self::ToIntVal),
            7 => Some(Self::ToFloatVal),
            8 => Some(Self::Implements),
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
            Self::ToIntVal => "to_int",
            Self::ToFloatVal => "to_float",
            Self::Implements => "implements (the test behind `has` and `dyn` patterns; not callable from scripts)",
        }
    }

    /// 按裸名找内建。编译器用它把 `print(...)` 编译成内建调用。
    ///
    /// 没有 `Ok` / `Err`：它们是 `Result` 的变体，走 enum 构造（ADR-028 5b）。
    pub fn by_name(name: &str) -> Option<Self> {
        match name {
            "print" => Some(Self::Print),
            "to_string" => Some(Self::ToStr),
            "to_int" => Some(Self::ToIntVal),
            "to_float" => Some(Self::ToFloatVal),
            _ => None,
        }
    }

    /// 按**路径**找内建：`reflect.name` 与 `std::reflect::name` 是同一个。
    ///
    /// 只认这两段/三段，别的一律 `None` —— 用户自己写个叫 `reflect` 的模块
    /// 也不会被这里抢走（`std` 是保留命名空间，`reflect` 挂在它下面）。
    ///
    /// 没有 `implements`：ADR-027 把 `reflect::implements` 删了（它是 `any`
    /// 的第二条开锁通道）。`Builtin::Implements` 只留给 `has` 和 `dyn` 模式。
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
            Self::ToIntVal | Self::ToFloatVal => 1,
        }
    }
}

/// 构造一条"调用内建函数"的 `Call`。
pub fn call_builtin(dst: u8, argc: u8, b: Builtin) -> Instr {
    Instr::new(Op::Call, dst, argc, 0, BUILTIN_BIT | b as u32)
}

/// 宿主函数位：和 `BUILTIN_BIT` 同时置位，低 28 位是宿主函数下标。
///
/// 为什么不复用内建编号：内建是**语言**的一部分，编号写死在
/// [`Builtin::from_index`] 里；宿主函数是**嵌入方**注入的，数量和顺序都不由
/// 语言决定。分两个 bit，两边各自演进，谁加东西都不会撞上对方的编号。
pub const HOST_BIT: u32 = 0x4000_0000;

/// 构造一条"调用宿主函数"的 `Call`。`idx` 是 `Unit::hosts` 的下标。
pub fn call_host(dst: u8, argc: u8, idx: u32) -> Instr {
    Instr::new(Op::Call, dst, argc, 0, BUILTIN_BIT | HOST_BIT | idx)
}

/// 这条 `Call` 是不是宿主函数。
pub const fn is_host(aux: u32) -> bool {
    aux & BUILTIN_BIT != 0 && aux & HOST_BIT != 0
}

/// 宿主函数在 `Unit::hosts` 里的下标。非宿主函数时返回值无意义。
pub const fn host_index(aux: u32) -> u32 {
    aux & !BUILTIN_BIT & !HOST_BIT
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

    #[test]
    fn host_call_does_not_collide_with_builtins() {
        let i = call_host(3, 2, 5);
        assert!(is_host(i.aux));
        assert_eq!(host_index(i.aux), 5);
        // 编号位互不污染：同一个 aux 不能被当成内建
        assert!(!is_host(call_builtin(3, 2, Builtin::Print).aux));
        // 编号位填满也不能把 HOST_BIT 顶掉（HOST_BIT 落在 BUILTIN_BIT 之外）
        assert!(is_host(call_host(1, 0, 0x0fff_ffff).aux));
    }
}
