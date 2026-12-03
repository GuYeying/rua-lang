//! 指令字。
//!
//! 8 字节定长：`op | a | b | c | aux(u32)`。v1 不做字节码序列化，
//! 所以 `Instr` 直接持有 `Op`，不经过字节往返（序列化随设计文档 §14.8 一起做）。

use crate::op::Op;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Instr {
    pub op: Op,
    /// 写入目标槽号 / 条件槽号。
    pub a: u8,
    /// 源槽号 / 立即数 / argc。
    pub b: u8,
    /// 第三源槽号。
    pub c: u8,
    /// 常量索引 / 跳转偏移 / 符号 id，按 op 解释。
    pub aux: u32,
}

impl Instr {
    pub const fn new(op: Op, a: u8, b: u8, c: u8, aux: u32) -> Self {
        Self { op, a, b, c, aux }
    }

    /// 只有 op + a 的指令。
    pub const fn unary(op: Op, a: u8, aux: u32) -> Self {
        Self::new(op, a, 0, 0, aux)
    }

    /// 三地址算术。
    pub const fn three(op: Op, dst: u8, lhs: u8, rhs: u8) -> Self {
        Self::new(op, dst, lhs, rhs, 0)
    }

    /// 相对跳转。
    pub const fn jump(op: Op, cond: u8, rel: i32) -> Self {
        Self::new(op, cond, 0, 0, rel as u32)
    }

    pub const fn rel(self) -> i32 {
        self.aux as i32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instr_is_8_bytes() {
        assert_eq!(core::mem::size_of::<Instr>(), 8);
    }

    #[test]
    fn jump_offset_roundtrips_negative() {
        let i = Instr::jump(Op::Jump, 0, -3);
        assert_eq!(i.rel(), -3);
    }
}
