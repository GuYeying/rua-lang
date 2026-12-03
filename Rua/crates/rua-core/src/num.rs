//! 数字的兜底类型与 3×3 算术分派。
//!
//! 设计文档 §4.4：`int`(i64) 与 `float`(f64) 内联在 `Value` 里走热路径；
//! `number` 只作边界兜底，出现即意味着一次装箱与拆箱。

use crate::value::Kind;

/// `Number` 内部可持有的数值。刻意收窄到"Rust 常用数字"，
/// 不做任意宽度的 BigInt —— 那会引出自己的一整套算术规则。
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum NumberBox {
    I8(i8),
    I16(i16),
    I32(i32),
    I64(i64),
    U8(u8),
    U16(u16),
    U32(u32),
    U64(u64),
    F32(f32),
    F64(f64),
}

impl NumberBox {
    pub fn to_i64(self) -> Option<i64> {
        match self {
            NumberBox::I8(v) => Some(v as i64),
            NumberBox::I16(v) => Some(v as i64),
            NumberBox::I32(v) => Some(v as i64),
            NumberBox::I64(v) => Some(v),
            NumberBox::U8(v) => Some(v as i64),
            NumberBox::U16(v) => Some(v as i64),
            NumberBox::U32(v) => Some(v as i64),
            NumberBox::U64(v) => i64::try_from(v).ok(),
            NumberBox::F32(_) | NumberBox::F64(_) => None,
        }
    }

    pub fn to_f64(self) -> f64 {
        match self {
            NumberBox::I8(v) => v as f64,
            NumberBox::I16(v) => v as f64,
            NumberBox::I32(v) => v as f64,
            NumberBox::I64(v) => v as f64,
            NumberBox::U8(v) => v as f64,
            NumberBox::U16(v) => v as f64,
            NumberBox::U32(v) => v as f64,
            NumberBox::U64(v) => v as f64,
            NumberBox::F32(v) => v as f64,
            NumberBox::F64(v) => v,
        }
    }
}

/// 运算落到哪条快路径上。`Boxed` 表示至少一侧是 `number`，需要先拆箱。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArithPath {
    IntInt,
    IntFloat,
    FloatInt,
    FloatFloat,
    Boxed,
}

/// 3×3 分派表。非数字 kind 返回 `None`（由调用方决定报错还是走运算符重载）。
pub const fn classify(lhs: Kind, rhs: Kind) -> Option<ArithPath> {
    use Kind as K;
    match (lhs, rhs) {
        (K::Int, K::Int) => Some(ArithPath::IntInt),
        (K::Int, K::Float) => Some(ArithPath::IntFloat),
        (K::Float, K::Int) => Some(ArithPath::FloatInt),
        (K::Float, K::Float) => Some(ArithPath::FloatFloat),
        (K::Number, _) | (_, K::Number) => Some(ArithPath::Boxed),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hot_cells_are_mapped() {
        assert_eq!(classify(Kind::Int, Kind::Int), Some(ArithPath::IntInt));
        assert_eq!(classify(Kind::Float, Kind::Float), Some(ArithPath::FloatFloat));
        assert_eq!(classify(Kind::Int, Kind::Float), Some(ArithPath::IntFloat));
        assert_eq!(classify(Kind::Float, Kind::Int), Some(ArithPath::FloatInt));
    }

    #[test]
    fn number_boxes_fall_back() {
        assert_eq!(classify(Kind::Number, Kind::Int), Some(ArithPath::Boxed));
        assert_eq!(classify(Kind::Float, Kind::Number), Some(ArithPath::Boxed));
    }

    #[test]
    fn non_numeric_returns_none() {
        assert_eq!(classify(Kind::Str, Kind::Int), None);
        assert_eq!(classify(Kind::Object, Kind::Object), None);
    }
}
