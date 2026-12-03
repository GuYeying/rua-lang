//! 代码生成：语义模型 → `Unit`。
//!
//! 本 crate 只做后端的两件事：**寄存器分配**和**指令发射**。
//! 它不解析源码、不查符号、不做类型检查 —— 那些都在 `rua-analysis`，
//! 且分析结果作为 `AnalyzedProgram` 传进来，**这里只读不重算**。
//!
//! 为什么强调"不重算"：检查和产码各算一遍是这套拆分唯一会失败的方式。
//! 一旦两边不一致，就会出现"检查说没问题、运行却炸"。
//!
//! 规划中的模块（随 M2 建立）：
//! - `emit`：指令发射 + 跳转回填
//! - `regalloc`：独立 pass，v1 一变量一槽；换线性扫描只改这里
//! - `expr` / `stmt` / `item`：AST 各层的降糖
//! - `consts`：常量池与字符串 intern 的落点

pub mod cache;
pub mod emit;
pub mod types;

pub use cache::CompileCache;

use std::sync::Arc;

use rua_analysis::{AnalyzedProgram, ModuleGraph};
use rua_bytecode::{CompileError, Unit};
use rua_core::ModuleLoader;

/// 编译器门面。
///
/// 两个接缝都是**注入**的，没有全局状态：
/// - `loader`：跨平台 IO 的唯一入口（必须给，没有默认实现）
/// - `cache`：默认 `None`，即"每次重新编译"
pub struct Compiler {
    loader: Box<dyn ModuleLoader>,
    cache: Option<CompileCache>,
}

impl Compiler {
    /// 不带缓存。缓存必须用 `with_cache` 显式打开。
    pub fn new(loader: Box<dyn ModuleLoader>) -> Self {
        Self {
            loader,
            cache: None,
        }
    }

    pub fn with_cache(mut self, cache: CompileCache) -> Self {
        self.cache = Some(cache);
        self
    }

    pub fn loader(&self) -> &dyn ModuleLoader {
        &*self.loader
    }

    pub fn has_cache(&self) -> bool {
        self.cache.is_some()
    }

    pub fn cache(&self) -> Option<&CompileCache> {
        self.cache.as_ref()
    }

    pub fn cache_mut(&mut self) -> Option<&mut CompileCache> {
        self.cache.as_mut()
    }

    /// 把已分析的产物编译成字节码。诊断已在前一阶段产出，这里只报后端错误
    /// （槽数超 255、跳转越界、尚未支持的结构）。
    pub fn compile(&self, program: &AnalyzedProgram) -> Result<Arc<Unit>, CompileError> {
        emit::compile_program(program).map(Arc::new)
    }

    /// 编译整个模块图：跨模块调用、`use` 解析后的联合编译。
    ///
    /// 与 `compile` 的关系：`compile` 只编一个模块（单文件/嵌入场景），
    /// `compile_graph` 编全程序。两者产出的 `Unit` 都是扁平的函数数组，
    /// 差别只在函数名带不带模块前缀。
    pub fn compile_graph(&self, graph: &ModuleGraph) -> Result<Arc<Unit>, CompileError> {
        emit::compile_graph(graph).map(Arc::new)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rua_core::MemoryLoader;

    #[test]
    fn cache_is_off_by_default() {
        let cc = Compiler::new(Box::new(MemoryLoader::new(Vec::new())));
        assert!(!cc.has_cache());
        assert!(cc.cache().is_none());
    }

    #[test]
    fn cache_turns_on_only_explicitly() {
        let cc =
            Compiler::new(Box::new(MemoryLoader::new(Vec::new()))).with_cache(CompileCache::new());
        assert!(cc.has_cache());
    }
}
