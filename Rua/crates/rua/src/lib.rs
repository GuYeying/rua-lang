//! Rua 门面：组装 loader / compiler / vm / std，暴露给宿主。
//!
//! 用户只 `use rua::prelude::*;`。这里是唯一知道所有 crate 的地方，
//! 也是 `ModuleCompiler` 注入 `Vm` 的地方（让 `rua-vm` 不依赖 `rua-compile`）。

pub use rua_core as core;
pub use rua_syntax as syntax;
pub use rua_vm as vm;

pub use rua_analysis::{
    analyze, analyze_parts, analyze_source, analyze_source_with, load_module_graph,
    load_module_graph_opts, load_module_graph_with, symbols_only, AnalyzedProgram, ExternalSymbols,
    LoadOptions, LoadedModule, ModuleGraph, Symbols, Ty, TypeTable,
};
pub use rua_bytecode::{disasm, Instr, Op, Unit};
pub use rua_compile::{CompileCache, Compiler, HostSig};
pub use rua_core::{ErrorKind, ModuleLoader, RuaError, Span, TypeId, Value};
pub use rua_syntax::{parse_source, Diagnostic, Module, Severity};
pub use rua_vm::{HostFn, Vm};

mod std_lib;
pub use std_lib::StdLoader;
/// 标准库的声明与实现（`std.math` / `std.string` / `std.time`，ADR-037）。
///
/// 装配顺序固定：`std::declare(&mut ext)` 在**分析之前**（让调用点过类型检查），
/// `std::install(&mut vm)` 在**编译之后**（编译产物只记名字）。
pub use rua_std as std;

/// 常用项。
pub mod prelude {
    pub use crate::core::{Kind, Value};
    pub use crate::vm::Vm;
    pub use crate::{RuaError, Span};
}

/// 版本号，`rua --version` 用。
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
