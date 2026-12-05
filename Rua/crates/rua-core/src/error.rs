//! 运行时错误。
//!
//! 与 `rua-syntax::Diagnostic` 刻意分开：诊断是编译期、可多条、带源码片段；
//! 运行时错误是单条、带调用栈、直接返回宿主。两者生命周期与消费者都不同。

use core::fmt;

use crate::span::{ModuleId, Span, SymbolId};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    TypeMismatch,
    FieldNotFound,
    NullAccess,
    Arity,
    DivideByZero,
    /// 整数算术结果超出 64 位范围（`+` / `-` / `*` / `/` / `%` / 一元 `-`）。
    ///
    /// 单独成一类而不是并进 `TypeMismatch`：两者的修法完全不同 ——
    /// 类型错了要改代码写得类型对，溢出了要改成能容纳更大范围的算法
    /// （`float`、拆项、或者业务上就该夹紧）。
    Overflow,
    IndexOutOfBounds,
    TraitNotImplemented,
    /// 对象所属模块被热重载且布局已变，旧对象不能再访问。
    StaleObject,
    /// `panic("msg")` 产生。
    UserError,
    /// 宿主 Rust 侧 panic 转换而来。
    HostError,
    StepLimit,
    MemoryLimit,
}

impl ErrorKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            ErrorKind::TypeMismatch => "类型不匹配",
            ErrorKind::FieldNotFound => "字段不存在",
            ErrorKind::NullAccess => "对 None 取值",
            ErrorKind::Arity => "参数个数不符",
            ErrorKind::DivideByZero => "除零",
            ErrorKind::Overflow => "整数溢出",
            ErrorKind::IndexOutOfBounds => "下标越界",
            ErrorKind::TraitNotImplemented => "未实现所需 trait",
            ErrorKind::StaleObject => "对象所属模块已重载，布局失效",
            ErrorKind::UserError => "脚本抛出的错误",
            ErrorKind::HostError => "宿主函数出错",
            ErrorKind::StepLimit => "指令步数超限",
            ErrorKind::MemoryLimit => "内存超限",
        }
    }
}

/// 调用栈的一帧。`line` / `col` 由行号表反查得到。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Frame {
    pub module: ModuleId,
    pub func: SymbolId,
    pub line: u32,
    pub col: u32,
}

#[derive(Clone, Debug)]
pub struct RuaError {
    pub kind: ErrorKind,
    pub message: String,
    pub span: Span,
    /// 由内向外。
    pub trace: Vec<Frame>,
}

impl RuaError {
    pub fn new(kind: ErrorKind, message: impl Into<String>, span: Span) -> Self {
        Self {
            kind,
            message: message.into(),
            span,
            trace: Vec::new(),
        }
    }

    pub fn with_trace(mut self, trace: Vec<Frame>) -> Self {
        self.trace = trace;
        self
    }
}

impl fmt::Display for RuaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} ({}:{}): {}",
            self.kind.as_str(),
            self.span.line,
            self.span.col,
            self.message
        )?;
        for frame in &self.trace {
            write!(
                f,
                "\n    at module {} · fn {} · {}:{}",
                frame.module.0, frame.func.0, frame.line, frame.col
            )?;
        }
        Ok(())
    }
}

impl std::error::Error for RuaError {}
