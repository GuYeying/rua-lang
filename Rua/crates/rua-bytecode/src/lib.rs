//! 字节码与编译产物：编译器与虚拟机之间的合同。
//!
//! 本 crate 不含执行逻辑、不含代码生成。`rua-compile` 与 `rua-vm` 都依赖它、
//! 互不依赖 —— 这条是"运行时不拖 parser 进二进制"的落地方式。
//! 指令集定义见设计文档 §8.5。

pub mod builtin;
pub mod disasm;
/// 闭包体融合：**对字节码形状的判定**（ADR-088），不含执行。
///
/// 放在这里而不是 `rua-vm`：判定只读 `Function`，而读它的有三处 ——
/// VM（决定走不走批量内核）、`rua disasm`（报给开发者）、`rua-aot`（报"没编成
/// 机器码，但会被批量路径接管"）。放 `rua-vm` 就只有 VM 能用，另外两处要么重复
/// 一遍判定，要么凭空多一条 crate 依赖。
pub mod fuse;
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
