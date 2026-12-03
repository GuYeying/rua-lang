//! 源码位置与符号标识。
//!
//! `Span` 是最小公共语言：语法层用它报诊断，运行时用它报 `RuaError`。
//! `Diagnostic` 只在 `rua-syntax` 里，因为运行时不需要它。

/// 源码区间。`line` / `col` 均为 1 起算。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Span {
    pub start: u32,
    pub end: u32,
    pub line: u32,
    pub col: u32,
}

impl Span {
    pub const fn new(start: u32, end: u32, line: u32, col: u32) -> Self {
        Self {
            start,
            end,
            line,
            col,
        }
    }

    pub const fn empty() -> Self {
        Self::new(0, 0, 0, 0)
    }

    /// 把两个区间合并成一个覆盖范围（行号取起点）。
    pub const fn to(self, other: Span) -> Self {
        Self {
            start: self.start,
            end: other.end,
            line: self.line,
            col: self.col,
        }
    }
}

/// 符号表下标（函数名、字段名、方法名共用一张表）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SymbolId(pub u32);

/// 模块表下标。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ModuleId(pub u32);
