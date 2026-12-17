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
/// 编译产物镜像：`.ruab` 的编解码（设计文档 §14.8）。
///
/// 单独暴露一层而不是只导出 `encode` / `decode`：宿主（含 WASM 宿主）要能
/// `rua::bytecode::image::decode(&bytes)` 直接把产物读进来。
pub use rua_bytecode as bytecode;
pub use rua_compile::{CompileCache, Compiler, HostSig};
pub use rua_core::{ErrorKind, ModuleLoader, RuaError, Span, TypeId, Value};
pub use rua_syntax::{parse_source, Diagnostic, Module, Severity};
pub use rua_vm::{CoroState, HostFn, JobState, PumpReport, Vm};

/// 绑定宏：`#[rua::func]` / `#[rua::interface]`。
///
/// 和 `rua::bridge::RuaObj` 配套：`interface` 为 trait 生成 `impl ... for RuaObj`，
/// `func` 把 `impl Trait` / `C: Trait` 参数换成一个 `RuaObj`。
pub use rua_macros::{func, handle, impls, interface, module, ty};
/// 脚本对象 → Rust trait 的桥。
pub use rua_vm::bridge;
/// 闭包体融合：判定单源（ADR-088）。
///
/// 暴露出来是为了让 `rua disasm` 之类的工具**用同一份判定**去报告"融了没有"，
/// 而不是在别处再写一遍白名单。判定逻辑只在 `rua-vm/src/fuse.rs` 里有一份。
pub use rua_vm::fuse;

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
