//! 字节码与编译产物：编译器与虚拟机之间的合同。
//!
//! 本 crate 不含执行逻辑、不含代码生成。`rua-compile` 与 `rua-vm` 都依赖它、
//! 互不依赖 —— 这条是"运行时不拖 parser 进二进制"的落地方式。
//! 指令集定义见设计文档 §8.5。

pub mod builtin;
pub mod disasm;
pub mod image;
pub mod instr;
pub mod liveness;
pub mod op;
pub mod pool;
pub mod profile;
pub mod unit;

pub use builtin::{
    BUILTIN_BIT, Builtin, HOST_BIT, call_builtin, call_host, decode_callee, host_index, is_host,
};
pub use instr::Instr;
pub use image::{ImageError, decode, encode};
pub use op::Op;
pub use pool::{Const, ConstantPool};
pub use profile::ProfileSlot;
pub use unit::{CompileError, CompiledFunction, Function, ModuleCompiler, SlotType, Unit};
