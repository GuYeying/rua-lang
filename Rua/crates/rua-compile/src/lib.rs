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

/// 一个宿主函数的编译期声明：名字 + 参数个数。
///
/// 只有这两样是**后端需要**的：名字决定调用点能不能解析，参数个数决定
/// `Call` 的 `argc` 对不对。返回值和参数类型都不在这里 —— 类型契约归
/// `rua_analysis::ExternalSymbols`（嵌入方 `declare_host_fn` / `declare_trait`），
/// 后端只负责发指令。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostSig {
    pub name: String,
    pub arity: usize,
}

impl HostSig {
    pub fn new(name: impl Into<String>, arity: usize) -> Self {
        Self {
            name: name.into(),
            arity,
        }
    }
}

/// 编译器门面。
///
/// 两个接缝都是**注入**的，没有全局状态：
/// - `loader`：跨平台 IO 的唯一入口（必须给，没有默认实现）
/// - `cache`：默认 `None`，即"每次重新编译"
pub struct Compiler {
    loader: Box<dyn ModuleLoader>,
    cache: Option<CompileCache>,
    /// 宿主函数声明。空表 = 纯脚本，调用点解析不到就走"未知函数"。
    hosts: Vec<HostSig>,
    /// 宿主挂在具名类型上的方法 `(类型, 方法名)`（`#[rua::impls]`）。
    ///
    /// 这些方法没有脚本 `impl`，descriptor 里查不到；编译器知道它们存在，
    /// 才能在静态调用点把"没有这个方法"降级成动态分派而不是报错。
    type_methods: Vec<(&'static str, &'static str)>,
    /// 宿主导出的结构：`(脚本全名, 字段表)`。给编译器补 descriptor 用 ——
    /// 有了它，脚本侧不用再手写一份 `struct` 声明。
    externals: Vec<(String, Vec<rua_analysis::FieldInfo>)>,
    /// 宿主导出的句柄类型名（`#[rua::handle]`）。
    ///
    /// 只用来给 `as Chunk` 发一个运行期能比的 `type_id`，不参与字段布局 ——
    /// 句柄在 `Unit.types` 里是一个零字段的 `TypeKind::Handle`。
    handles: Vec<String>,
    /// 句柄构造器：`Counter { n: 5 }` 编成一次宿主工厂调用。
    ///
    /// 空表意味着所有句柄都构造不了，`Counter { … }` 报"不是 struct"。
    handle_ctors: std::collections::HashMap<String, rua_analysis::HandleCtor>,
}

impl Compiler {
    /// 不带缓存。缓存必须用 `with_cache` 显式打开。
    pub fn new(loader: Box<dyn ModuleLoader>) -> Self {
        Self {
            loader,
            cache: None,
            hosts: Vec::new(),
            type_methods: Vec::new(),
            externals: Vec::new(),
            handles: Vec::new(),
            handle_ctors: std::collections::HashMap::new(),
        }
    }

    /// 声明一个宿主函数。嵌入方必须在这之后编译，否则调用点解析不到。
    ///
    /// 声明只是"让编译器认得这个名字和参数个数"；**真正能跑**还要在
    /// `Vm` 上 `register` 一份同名的实现 —— 两边分开是故意的：编译产物
    /// 可以序列化、离线预编译，宿主实现到时候再挂。
    pub fn with_host(mut self, name: impl Into<String>, arity: usize) -> Self {
        self.hosts.push(HostSig::new(name, arity));
        self
    }

    /// 批量版 `with_host`：吃 `#[rua::impls]` 生成的关联函数清单
    /// （`::RUA_HOSTS_类型`），宿主不用逐条手抄名字和参数个数。
    pub fn with_hosts(mut self, list: &[(&'static str, usize)]) -> Self {
        for (name, arity) in list {
            self.hosts.push(HostSig::new(*name, *arity));
        }
        self
    }

    /// 声明一个宿主方法 `(类型, 方法名)`，对应 `#[rua::impls]` 或
    /// `#[rua::func(method = "…")]` 生成的那一份。
    ///
    /// 和 `with_host` 分开是因为它不加名字到 `hosts`（方法的实现走
    /// `register_type_method`，不是自由函数），只影响静态调用点要不要报错。
    pub fn with_type_method(mut self, ty: &'static str, name: &'static str) -> Self {
        self.type_methods.push((ty, name));
        self
    }

    /// 一次声明一批，直接吃宏生成的清单：
    ///
    /// ```ignore
    /// let cc = cc.with_type_methods(__RUA_METHODS_VEC2);   // #[rua::impls]
    /// let cc = cc.with_type_methods(__RUA_METHODS_DEMO);   // #[rua::module]
    /// ```
    ///
    /// 清单是 `&'static [(&str, &str)]`，由宏写字面量，不需要手工维护。
    pub fn with_type_methods(mut self, list: &'static [(&'static str, &'static str)]) -> Self {
        self.type_methods.extend_from_slice(list);
        self
    }

    pub fn type_methods(&self) -> &[(&'static str, &'static str)] {
        &self.type_methods
    }

    pub fn hosts(&self) -> &[HostSig] {
        &self.hosts
    }

    /// 把宿主导出的结构交给编译器，脚本侧就不用再写一份 `struct` 声明：
    ///
    /// ```ignore
    /// let mut ext = ExternalSymbols::default();
    /// demo::__rua_ty_Vec2(&mut ext);          // #[rua::ty]
    /// let graph = load_module_graph_with("main", &loader, &ext);
    /// let cc = Compiler::new(loader).with_externals(&ext);
    /// ```
    ///
    /// 合成分 descriptor 时字段偏移、`size`、`layout_hash` 与脚本 struct 同一套
    /// 规则，所以值语义的那条路（`RuaTy::to_value` / `from_value` 按字段拷）
    /// 原样成立。
    ///
    /// 只取**脚本里没有**的名字：脚本自己声明了同名 `struct` 就以脚本为准，
    /// 那是它真正的布局来源。
    ///
    /// 注意必须传**分析用的同一份** `ext`：类型名、字段表要两边一致，否则分析
    /// 期认得的类型编译期认不得。
    pub fn with_externals(mut self, ext: &rua_analysis::ExternalSymbols) -> Self {
        for (name, fields) in &ext.fields {
            self.externals.push((name.clone(), fields.clone()));
        }
        // 句柄只登记名字：它们没有字段，进类型表是为了 `as` 能判。
        for name in &ext.handles {
            self.handles.push(name.clone());
        }
        for (ty, ctor) in &ext.handle_ctors {
            self.handle_ctors.insert(ty.clone(), ctor.clone());
        }
        self
    }

    /// 单独声明一个句柄构造器（不经过 `ExternalSymbols` 的场景）。
    pub fn with_handle_ctor(mut self, ty: impl Into<String>, factory: impl Into<String>, params: &[&str]) -> Self {
        self.handle_ctors.insert(
            ty.into(),
            rua_analysis::HandleCtor {
                factory: factory.into(),
                params: params.iter().map(|p| p.to_string()).collect(),
            },
        );
        self
    }

    /// 单独声明一个宿主句柄类型。
    ///
    /// 走 `with_externals` 时自动带上，这个方法只给手工拼 `Compiler` 的场景用
    /// （例如不经过 `ExternalSymbols` 的测试或 AOT 工具）。
    pub fn with_handle(mut self, name: impl Into<String>) -> Self {
        self.handles.push(name.into());
        self
    }

    pub fn handles(&self) -> &[String] {
        &self.handles
    }

    pub fn externals(&self) -> &[(String, Vec<rua_analysis::FieldInfo>)] {
        &self.externals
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
        emit::compile_program_with(program, &self.hosts, &self.type_methods).map(Arc::new)
    }

    /// 编译整个模块图：跨模块调用、`use` 解析后的联合编译。
    ///
    /// 与 `compile` 的关系：`compile` 只编一个模块（单文件/嵌入场景），
    /// `compile_graph` 编全程序。两者产出的 `Unit` 都是扁平的函数数组，
    /// 差别只在函数名带不带模块前缀。
    pub fn compile_graph(&self, graph: &ModuleGraph) -> Result<Arc<Unit>, CompileError> {
        emit::compile_graph_with_externals(
            graph,
            &self.hosts,
            &self.type_methods,
            &self.externals,
            &self.handles,
            &self.handle_ctors,
        )
        .map(Arc::new)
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
