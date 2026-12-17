//! 模块图：`use` → loader → 递归加载 → 拓扑序 → 逐模块分析。
//!
//! 这是"多文件项目"那一步。三条规则（设计文档 §6.1）：
//!
//! 1. **`use` 是编译期行为**：没有运行时动态导入，加载全部发生在编译前。
//! 2. **`std` 是内建命名空间**：`use std::gc` 不去磁盘找 `std/gc.rua`，直接放行（由 `rua-std` 提供）。
//! 3. **环按 SCC 分级**（设计文档 §6.4）：只含声明的环合法；环里出现"加载时必须
//!    执行"的代码才是错误。判定集中在 [`Loader::check_init_cycles`]。
//!
//! 跨模块可见性是**显式**的：模块 B 的符号只有被 A `use` 之后 A 才看得见，
//! 否则就是未定义的名字 —— 和变量一个待遇。

use std::collections::HashMap;

use rua_core::ModuleLoader;
use rua_syntax::ast::{Item, Module};
use rua_syntax::{Diagnostic, Span};

use crate::{
    ExternalSymbols, KnownTypes, ModuleExports, Symbols, TypeTable, analyze_parts, symbols_only,
    types::{join_module, qualify_name, split_module_prefix},
};

/// 一个已加载并分析过的模块。
///
/// **模块 ≠ 文件**（ADR-078）：`mod a { ... }` 也是这里的一个节点，
/// 它和文件模块共用 `src`（`file` 指向父文件），只是内容只占文件的一段。
pub struct LoadedModule {
    /// 逻辑路径：`game.entity`
    pub logical: String,
    /// 交给 loader 的源码（诊断渲染要用它取行）
    pub src: String,
    /// 这段代码真正来自哪个文件（诊断显示用）。内联模块指向父文件。
    pub file: String,
    /// 内容来自文件还是 `mod a { ... }`。
    pub inline: bool,
    /// 声明它的是哪个模块（`mod a { ... }` 的父；文件模块为 `None`）。
    ///
    /// 这份"包含关系"不能由名字推出来：`a.b` 既可能是 `a.rua` 里的 `mod b`，
    /// 也可能来自 `a/b.rua` —— 前者父是 `a`，后者父是"根"（`None`）。
    pub parent: Option<usize>,
    /// 这个模块自己是不是 `pub mod`（ADR-078 补遗）。
    ///
    /// `false` 时它只在"声明它的那层模块的子树内"可见 —— 外面写 `a::b::f`
    /// 会被当成"模块 `a.b` 是私有的"。用 `use` 顺带发现的文件模块算 `true`：
    /// 没人声明过它，就没有"私有"的出处。
    pub is_pub: bool,
    /// 是不是由 `mod a` / `mod a;` **显式声明**的。
    ///
    /// 区分"先被 `use` 顺带加载、父文件里又写了 `mod a;`"这种情况：那时要
    /// 认下声明（补 `parent` / `is_pub`），而不是报"定义了两遍"。
    pub declared: bool,
    pub module: Module,
    pub symbols: Symbols,
    /// 表达式级类型标注（JIT 元数据来源）
    pub types: TypeTable,
    /// 语法错误 + 加载错误 + 语义诊断，全部属于这个模块。
    pub diagnostics: Vec<Diagnostic>,
}

impl LoadedModule {
    /// 诊断里显示的路径：`game/entity.rua`
    pub fn display_path(&self) -> String {
        self.file.clone()
    }

    /// 交给后端编译：转成 `AnalyzedProgram`（**不重算**任何东西）。
    pub fn into_program(self) -> crate::AnalyzedProgram {
        crate::AnalyzedProgram {
            module: self.module,
            symbols: self.symbols,
            diagnostics: self.diagnostics,
            types: self.types,
        }
    }
}

/// 模块图。
pub struct ModuleGraph {
    pub entry: String,
    /// 加载顺序（按下标）；`order` 是拓扑序，被依赖的在前。
    pub modules: Vec<LoadedModule>,
    pub order: Vec<usize>,
    /// 环（强连通分量，size > 1 或自环）。
    ///
    /// **有环不等于有错**：环里只要全是声明（`fn` / `struct` / `enum` / `trait` /
    /// `impl`），就按 SCC 联合检查，合法。只有"初始化环"才是 error。
    pub cycles: Vec<Vec<String>>,
}

impl ModuleGraph {
    pub fn module(&self, logical: &str) -> Option<&LoadedModule> {
        self.modules.iter().find(|m| m.logical == logical)
    }

    pub fn has_errors(&self) -> bool {
        self.modules.iter().any(|m| {
            m.diagnostics
                .iter()
                .any(|d| d.severity == rua_syntax::Severity::Error)
        })
    }

    pub fn error_count(&self) -> usize {
        self.modules
            .iter()
            .flat_map(|m| m.diagnostics.iter())
            .filter(|d| d.severity == rua_syntax::Severity::Error)
            .count()
    }

    pub fn diagnostics(&self) -> usize {
        self.modules.iter().map(|m| m.diagnostics.len()).sum()
    }
}

enum Dep {
    Resolved,
    Missing,
    Cycle,
}

/// 分项计时用的时钟。
///
/// `wasm32-unknown-unknown` 上 `std::time::Instant::now()` 是**编译过、运行
/// 时 panic** —— 那一层没有时钟实现。这些计时只服务于 `RUA_TRACE_TIME` 的
/// 诊断输出，不是功能，所以在 wasm 上退化成恒 0，而不是让整段代码炸掉。
///
/// 这里刻意不加 feature：`rua-analysis` 是所有前端共用的内核，给它一个
/// "wasm 必须关掉"的能力位，等于又添一种"关掉才编得过"的组合 —— 那正是
/// `rua-std` 的 `io` 踩过的坑。按目标平台在编译期决定，没有组合要记。
struct Clock(Option<std::time::Instant>);

impl Clock {
    #[cfg(not(target_family = "wasm"))]
    fn now() -> Self {
        Self(Some(std::time::Instant::now()))
    }

    #[cfg(target_family = "wasm")]
    fn now() -> Self {
        Self(None)
    }

    fn ns(&self) -> u128 {
        self.0.map(|t| t.elapsed().as_nanos()).unwrap_or(0)
    }
}

struct Loader<'a> {
    loader: &'a dyn ModuleLoader,
    /// 宿主注册的外部声明。`use demo::Codec;` 里的 `demo` 是宿主模块（没有源码）
    /// 还是脚本模块，靠这里的 `modules` 分。
    globals: &'a ExternalSymbols,
    opts: LoadOptions,
    /// 入口模块的逻辑名（`main`）。crate 根作用域与"根模块"靠它对应。
    root: String,
    /// 分项计时（纳秒）。只在 `RUA_TRACE_TIME` 有值时才打印，其余时候只是
    /// 几个 `Instant` 的加减 —— 代价可以忽略，但它能回答"时间花在解析、
    /// 符号收集还是推导上"，调性能时没有它只能猜。
    parse_ns: u128,
    collect_ns: u128,
    analyze_ns: u128,
    state: HashMap<String, State>,
    index: HashMap<String, usize>,
    modules: Vec<LoadedModule>,
    order: Vec<usize>,
}

#[derive(Clone, Copy, PartialEq)]
enum State {
    Visiting,
    Done,
}

/// 从入口模块加载整张图。
///
/// `entry` 是逻辑路径（`game.main`），不是文件路径 —— 文件怎么找是 loader 的事。
pub fn load(entry: &str, loader: &dyn ModuleLoader) -> ModuleGraph {
    load_with(entry, loader, &ExternalSymbols::default())
}

/// 加载选项。
///
/// `check = false` 是给脚本场景留的应急门：**推导照跑**（emit 需要类型表，
/// 跳过它会改变代码生成），关掉的只是"静态错误阻断执行"。实现上分两步：
/// 丢掉 error 级诊断，并跳过跨模块 impl 冲突扫描（那是图里唯一的 O(n²) 遍）。
///
/// 它不是"提速开关" —— 诊断字符串的生成在总耗时里占比极低，真正花时间的是
/// 解析、类型推导和字节码生成，那三件关不掉。
#[derive(Clone, Copy, Debug)]
pub struct LoadOptions {
    pub check: bool,
}

impl Default for LoadOptions {
    fn default() -> Self {
        Self { check: true }
    }
}

/// 同上，额外带一份全局外部声明（宿主注册），对所有模块可见。
pub fn load_with(entry: &str, loader: &dyn ModuleLoader, globals: &ExternalSymbols) -> ModuleGraph {
    load_opts(entry, loader, globals, LoadOptions::default())
}

/// 带加载选项的入口：`check = false` 时静态错误不阻断（见 [`LoadOptions`]）。
pub fn load_opts(
    entry: &str,
    loader: &dyn ModuleLoader,
    globals: &ExternalSymbols,
    opts: LoadOptions,
) -> ModuleGraph {
    let mut l = Loader {
        loader,
        globals,
        opts,
        root: entry.to_string(),
        parse_ns: 0,
        collect_ns: 0,
        analyze_ns: 0,
        state: HashMap::new(),
        index: HashMap::new(),
        modules: Vec::new(),
        order: Vec::new(),
    };

    // `std.result` 是 prelude 的一部分：`Result` 这个类型名与 `Ok` / `Err`
    // 两个变体名不写 `use` 也要在（`?` 也认它）。没人 `use` 也得进图，
    // 否则纯用 `Ok(1)` 的程序会构造不出值。loader 没这份源码时（内置空 loader）
    // 跳过 —— 分析层自己有一份同形状的兜底定义。
    if l.loader.exists("std.result") {
        l.visit("std.result", None, Span::empty());
    }
    l.visit(entry, None, Span::empty());

    // 环在 DFS 阶段只标记不判罚：算出 SCC 才知道"这个环里有没有会执行的东西"
    let (_scc_of, cycles) = l.compute_sccs();
    l.check_init_cycles(&cycles);
    l.order = l.topological_order();
    l.analyze_all(globals);

    // 宿主签名里写了 `dyn X`，但 `X` 从没导出过：脚本侧永远满足不了这个参数
    // （`impl X for ...` 会先在别处报"没有 trait X"）。那条错误的落点离真正的
    // 原因 —— 宿主那一行声明 —— 很远，所以在入口模块上把指针拨回去。
    // 声明顺序不管：`declare_host_fn_full` 只记录，这里才核对。
    //
    // 脚本自己定义的 `trait X` 也算数：宿主签名可以引用脚本侧的接口
    // （`an_object_that_does_not_implement_the_trait_is_rejected_at_analysis`
    // 就是这种用法）。
    if let Some(&root_idx) = l.index.get(entry) {
        let mut known: Vec<String> = globals.traits.keys().cloned().collect();
        for m in &l.modules {
            known.extend(m.symbols.traits.keys().cloned());
        }
        known.sort();
        known.dedup();
        // 签名里写的是末段名（`dyn Codec`），声明里是带模块前缀的全名
        // （`demo::Codec`）。按"精确命中，否则唯一末段"归一 —— 和类型名同一条规则。
        let resolve = |name: &str| -> Option<String> {
            let full = globals.resolve_name(name);
            if known.iter().any(|k| *k == full) {
                return Some(full);
            }
            if name.contains("::") {
                return None;
            }
            let suffix = format!("::{name}");
            let mut hit: Option<&String> = None;
            for k in &known {
                if !k.ends_with(&suffix) {
                    continue;
                }
                if hit.is_some() {
                    return None; // ambiguous: two modules each export a trait with this name
                }
                hit = Some(k);
            }
            hit.cloned()
        };

        let mut seen: Vec<String> = Vec::new();
        for r in &globals.host_trait_refs {
            let owner = &r.owner;
            let slot = &r.slot;
            // 串本身就不是合法类型（`dyn Codec?`）：先修串，别去查表 —— 否则
            // 报的是"trait `Codec?` 没有导出"，一个根本不存在、也永远导不出的名字。
            if let Some(bad) = r.malformed {
                let key = format!("bad:{}", r.ty);
                if seen.contains(&key) {
                    continue;
                }
                seen.push(key);
                l.modules[root_idx].diagnostics.push(
                    Diagnostic::error(
                        format!(
                            "host export `{owner}` has an invalid {} type string `{}`: `dyn {}` cannot be followed by `{bad}`",
                            slot, r.ty, r.trait_name
                        ),
                        Span::empty(),
                    )
                    .with_note("`?` may only follow a complete type (`string?`), not a `dyn X`"),
                );
                continue;
            }
            let trait_name = r.trait_name.as_str();
            if resolve(trait_name).is_some() {
                continue;
            }
            if seen.iter().any(|k| k == trait_name) {
                continue;
            }
            seen.push(trait_name.to_string());
            l.modules[root_idx].diagnostics.push(
                Diagnostic::error(
                    format!(
                        "host export `{owner}` declares `dyn {trait_name}` in its {slot}, but trait `{trait_name}` is not exported"
                    ),
                    Span::empty(),
                )
                .with_note("export it with `#[rua::interface]`, or declare it by hand via `ExternalSymbols::declare_trait`"),
            );
        }
    }

    if std::env::var_os("RUA_TRACE_TIME").is_some() {
        let ms = |ns: u128| ns as f64 / 1e6;
        eprintln!(
            "trace: parse {:.2}ms  symbols {:.2}ms  analyze {:.2}ms  ({} modules, check {})",
            ms(l.parse_ns),
            ms(l.collect_ns),
            ms(l.analyze_ns),
            l.modules.len(),
            if opts.check { "on" } else { "off" },
        );
    }

    // `check = false` 的过滤发生在 `analyze_all` 内部（只针对分析期诊断）：
    // 语法错误、找不到模块、初始化环这些**加载期**错误必须留下 —— AST 不完整时
    // 放行去 emit 只会得到更难看的崩溃。

    let cycles: Vec<Vec<String>> = cycles
        .iter()
        .map(|c| c.iter().map(|&i| l.modules[i].logical.clone()).collect())
        .collect();

    ModuleGraph {
        entry: entry.to_string(),
        modules: l.modules,
        order: l.order,
        cycles,
    }
}

/// 一条 `use` 里与"模块部分"有关的信息。只需要这些，不必克隆整棵 AST。
struct UseSpec {
    path: Vec<String>,
    /// 花括号形态：`use a::b::{ X }` 的 `path` 必然是模块。
    brace: bool,
    /// `use super::*;` 这类"把祖先模块整个拉进来"（ADR-078 补遗）。
    glob: bool,
    span: Span,
}

impl Loader<'_> {
    /// 根模块的内联子模块直接挂在 crate 根下（`a`），其余模块正常嵌套（`a.b`）。
    ///
    /// 这是全系统唯一的"根特例"：`main.rua` 就坐在 loader 根目录里，
    /// 它旁边的 `a.rua` 叫 `a` —— 不这样映射，"内联 `mod` ≡ 同目录文件"
    /// 这条等价关系在入口处就断了（ADR-078）。
    fn child_path(&self, parent: &str, name: &str) -> String {
        if parent == self.root {
            name.to_string()
        } else {
            format!("{parent}.{name}")
        }
    }

    /// 一条 `use` 指向哪个模块（ADR-078）。
    ///
    /// 从 crate 根（或 `self::` / `super::` 给的基线）逐段走：某一段命中
    /// 已注册模块或 loader 里的文件，它就是模块；整条都不是模块时，最后一段
    /// 当项、前面当模块。**不再"从最长前缀往回退着猜"** —— 模块部分必须确定，
    /// 猜错就会把"模块里没有这个项"报成"模块不存在"。
    fn probe(&self, u: &UseSpec, cur: &str) -> String {
        let (base, used) = split_module_prefix(&u.path, cur, &self.root);
        let rest = &u.path[used..];

        // `use std;` —— 内建命名空间本身，没有可加载的源码
        if used == 0 && rest.len() == 1 && rest[0] == "std" {
            return "std".to_string();
        }

        if u.brace {
            let m = join_module(&base, rest, &self.root);
            return if m.is_empty() { self.root.clone() } else { m };
        }

        for k in (1..=rest.len()).rev() {
            let cand = join_module(&base, &rest[..k], &self.root);
            // `std` 只是搜索根，不是可加载的模块：放它命中会让 `use std::io`
            // 静默成功，后面的每一处调用再各报一次"未知函数"（ADR-037）。
            if cand == "std" {
                continue;
            }
            if self.index.contains_key(&cand)
                || is_builtin_namespace(&cand)
                || self.loader.exists(&cand)
            {
                return cand;
            }
        }

        // 整条都不是模块：最后一段是项
        if !base.is_empty() {
            return base;
        }
        if rest.len() > 1 {
            let parent = join_module("", &rest[..rest.len() - 1], &self.root);
            // 父路径是 `std`：报全路径，让诊断说"`std.io` 未找到"（ADR-037）
            if parent == "std" {
                return join_module("", rest, &self.root);
            }
            if !parent.is_empty() {
                return parent;
            }
        }
        // 单段且什么都没命中：`use game;` 而磁盘上只有 `game/mod.rua` 时按
        // "模块不存在"报，才给得到"改名"的提示。但如果这个名字就是**根模块自己的项**
        // （`use helper;`），它不是模块，退回根，别编出一条"模块未找到"。
        if rest.len() == 1 {
            let m = join_module(&base, rest, &self.root);
            let root_item = self
                .index
                .get(&self.root)
                .is_some_and(|&i| self.modules[i].symbols.has_item(&rest[0]));
            if !m.is_empty() && !root_item {
                return m;
            }
        }
        self.root.clone()
    }

    /// 本模块自己的 `use` 声明（不含内联子模块的 —— 那是子模块自己的事）。
    fn uses_of(&self, idx: usize) -> Vec<UseSpec> {
        self.modules[idx]
            .module
            .items
            .iter()
            .filter_map(|it| match it {
                Item::Use(u) => Some(UseSpec {
                    path: u.path.clone(),
                    brace: u.items.is_some(),
                    glob: u.glob,
                    span: u.span,
                }),
                _ => None,
            })
            .collect()
    }

    /// 这个逻辑名是「内建命名空间，而且 loader 里没有对应源码」吗？
    ///
    /// `std` 系列分两种：
    ///
    /// * `std.result` 这类有 `.rua` 源码（编进二进制的标准库），走正常加载 ——
    ///   它和用户的模块没有区别；
    /// * `std.reflect` 这类只有宿主注册的函数、没有源码，仍然跳过加载，
    ///   符号从 `ExternalSymbols` 来。
    fn is_loaderless_builtin(&self, logical: &str) -> bool {
        is_builtin_namespace(logical) && !self.loader.exists(logical)
    }

    /// 登记一个模块节点（文件模块与内联模块共用这条路径）。
    #[allow(clippy::too_many_arguments)]
    fn push_module(
        &mut self,
        logical: String,
        module: Module,
        src: String,
        file: String,
        inline: bool,
        parent: Option<usize>,
        is_pub: bool,
        declared: bool,
        diagnostics: Vec<Diagnostic>,
    ) -> usize {
        let t = Clock::now();
        let symbols = symbols_only(&module, &ExternalSymbols::default(), &logical);
        self.collect_ns += t.ns();

        let idx = self.modules.len();
        self.modules.push(LoadedModule {
            logical: logical.clone(),
            src,
            file,
            inline,
            parent,
            is_pub,
            declared,
            module,
            symbols,
            types: TypeTable::default(),
            diagnostics,
        });
        self.index.insert(logical, idx);
        idx
    }

    /// 模块 `x` 从模块 `from` 里看是不是可见（`pub mod` 链，ADR-078 补遗）。
    ///
    /// 三条：
    /// * 自己与祖先永远可见 —— 你就住在里面；
    /// * 声明它的那层 `P` 是 `from` 或 `from` 的祖先 → 可见（`mod b` 的私有
    ///   只在 `a` 的子树内，`a` 的子树包含 `a` 自己也包含 `a.b`）；
    /// * 其余情况必须自己带 `pub`，再往上递归问 `P` 可不可见。
    fn module_visible(&self, x: usize, from: usize) -> bool {
        if x == from || self.is_ancestor(x, from) {
            return true;
        }
        let Some(p) = self.modules[x].parent else {
            return true; // the root module
        };
        if self.modules[x].is_pub {
            self.module_visible(p, from)
        } else {
            p == from || self.is_ancestor(p, from)
        }
    }

    /// `x` 是不是 `m` 的祖先（不含 `m` 自己）。
    fn is_ancestor(&self, x: usize, m: usize) -> bool {
        let mut p = self.modules[m].parent;
        while let Some(pi) = p {
            if pi == x {
                return true;
            }
            p = self.modules[pi].parent;
        }
        false
    }

    /// 拓扑序：被依赖的模块排在依赖它的模块前面。
    ///
    /// 登记顺序是 DFS 的**进入**顺序（入口在最前），而 `order` 的口径一直是
    /// "被依赖的在前"。内联模块与 `mod a;` 让 DFS 在同一文件里嵌套，进入顺序
    /// 不再等于拓扑序，所以这里按 `use` 依赖重算一次。
    fn topological_order(&self) -> Vec<usize> {
        let mut out = Vec::with_capacity(self.modules.len());
        let mut mark = vec![0u8; self.modules.len()];
        for i in 0..self.modules.len() {
            self.topo_visit(i, &mut mark, &mut out);
        }
        out
    }

    fn topo_visit(&self, i: usize, mark: &mut [u8], out: &mut Vec<usize>) {
        if mark[i] != 0 {
            return; // done, or on the stack (a cycle, reported by SCC)
        }
        mark[i] = 1;
        let cur = self.modules[i].logical.clone();
        for u in self.uses_of(i) {
            let m = self.probe(&u, &cur);
            if let Some(&j) = self.index.get(&m) {
                self.topo_visit(j, mark, out);
            }
        }
        mark[i] = 2;
        out.push(i);
    }

    /// 把本模块里的 `mod a { ... }` / `mod a;` 登记成子模块。
    ///
    /// 内联模块与文件模块产出**同一种节点**（ADR-078）；`mod a;` 只是显式
    /// 要求"内容在子路径对应的文件里"，与 `use` 自动发现走同一个 loader。
    fn expand_inline(&mut self, idx: usize) {
        let parent = self.modules[idx].logical.clone();
        let file = self.modules[idx].file.clone();
        let src = self.modules[idx].src.clone();

        // 先把声明搬出来，避免边遍历边改 AST。父模块保留 `Item::Mod` 节点
        // （它现在是个空壳），子模块拿走 `items` —— 一份源码只解析一次。
        let mut pending: Vec<(String, bool, bool, Vec<Item>, Span)> = Vec::new();
        for it in &mut self.modules[idx].module.items {
            if let Item::Mod(m) = it {
                pending.push((
                    m.name.clone(),
                    m.semicolon,
                    m.is_pub,
                    std::mem::take(&mut m.items),
                    m.span,
                ));
            }
        }

        for (name, semicolon, is_pub, items, span) in pending {
            let child = self.child_path(&parent, &name);
            if let Some(&old) = self.index.get(&child) {
                // 先被 `use` 顺带加载、这里才写声明：认下声明（补父子关系与可见性），
                // 内容已经在内存里，不再读第二次。**两个声明**才算真的重复。
                let adoptable = !self.modules[old].declared
                    && semicolon
                    && self.modules[old].inline == false;
                if adoptable {
                    self.modules[old].declared = true;
                    self.modules[old].parent = Some(idx);
                    self.modules[old].is_pub = is_pub;
                    self.expand_inline(old);
                    continue;
                }
                self.modules[idx].diagnostics.push(Diagnostic::error(
                    format!("module `{child}` is defined twice: `mod {name}` conflicts with another module of the same name"),
                    span,
                ));
                continue;
            }

            if semicolon {
                let t = Clock::now();
                let loaded = self.loader.load(&child);
                match loaded {
                    Ok(s) => {
                        let (mut m, bag) = rua_syntax::parse_source(&s.text);
                        self.parse_ns += t.ns();
                        rua_syntax::paths::absolutize(&mut m, &child, &self.root);
                        let path = self.loader.display_path(&child);
                        let cidx = self.push_module(
                            child.clone(),
                            m,
                            s.text,
                            path,
                            false,
                            Some(idx),
                            is_pub,
                            true,
                            bag.into_items(),
                        );
                        self.state.insert(child, State::Done);
                        self.expand_inline(cidx);
                    }
                    Err(e) => {
                        let rel = child.replace('.', "/");
                        let msg = match e {
                            rua_core::LoaderError::NotFound => format!(
                                "`mod {name};` cannot find module `{child}` (expected the file {rel}.rua)"
                            ),
                            rua_core::LoaderError::Io(why) => {
                                format!("`mod {name};` failed to read `{child}`: {why}")
                            }
                            rua_core::LoaderError::Refused(why) => {
                                format!("`mod {name};` refused to load `{child}`: {why}")
                            }
                        };
                        self.modules[idx]
                            .diagnostics
                            .push(Diagnostic::error(msg, span));
                    }
                }
            } else {
                // 同名文件与内联模块互斥：两个来源写不出同一个模块
                if self.loader.exists(&child) {
                    self.modules[idx].diagnostics.push(
                        Diagnostic::error(
                            format!(
                                "`mod {name}` has the same name as the file `{}.rua`: a module cannot have two sources",
                                child.replace('.', "/")
                            ),
                            span,
                        )
                        .with_note("drop one of them; keep the file version if you want to share it across files"),
                    );
                }
                let view = Module { items, span };
                let cidx = self.push_module(
                    child.clone(),
                    view,
                    src.clone(),
                    file.clone(),
                    true,
                    Some(idx),
                    is_pub,
                    true,
                    Vec::new(),
                );
                self.state.insert(child, State::Done);
                self.expand_inline(cidx);
            }
        }
    }

    /// 某模块的直接子模块（`mod a { ... }` / `mod a;` 声明的）。
    fn children_of(&self, idx: usize) -> Vec<usize> {
        self.modules
            .iter()
            .enumerate()
            .filter(|(_, m)| m.parent == Some(idx))
            .map(|(i, _)| i)
            .collect()
    }

    /// 把某模块**及其后代**的导出面并进外部表（只并 `pub` 的）。
    ///
    /// 子树是"包含"关系（`parent` 链），不是名字前缀：`a/b.rua` 与
    /// `a.rua` 里的 `mod b` 同名不同源，只有后者是 `a` 的子树（ADR-078）。
    ///
    /// `from` 是"谁在看"：`mod b`（没写 `pub`）的项只在 `a` 的子树内露面，
    /// 外面 `use a;` 之后 `a::b::f` 拿不到（ADR-078 补遗）。
    fn export_subtree(&self, root: usize, from: usize, into: &mut ExternalSymbols, bare: bool) {
        let mut stack = vec![root];
        let mut seen = vec![false; self.modules.len()];
        while let Some(i) = stack.pop() {
            if seen[i] {
                continue;
            }
            seen[i] = true;
            if !self.module_visible(i, from) {
                continue; // cannot even reach this module, let alone its subtree
            }
            export_into(
                &self.modules[i].logical,
                &self.modules[i].symbols,
                into,
                true,
                bare,
            );
            stack.extend(self.children_of(i));
        }
    }

    /// 只并直接子模块的子树：`mod a { ... }` 的内容对声明它的模块天然可见。
    ///
    /// **只登记限定名**（`a::f`）：子模块的裸名不并进父作用域，否则
    /// `mod a { struct Point }` 会顶掉父文件里的 `Point`（同文件不该有这种暗撞）。
    fn export_children(&self, idx: usize, into: &mut ExternalSymbols) {
        for c in self.children_of(idx) {
            self.export_subtree(c, idx, into, false);
        }
    }

    /// 直接依赖边（只含已成功加载的模块）。
    fn adjacency(&self) -> Vec<Vec<usize>> {
        (0..self.modules.len())
            .map(|i| {
                let cur = self.modules[i].logical.clone();
                self.uses_of(i)
                    .into_iter()
                    .map(|u| self.probe(&u, &cur))
                    .filter_map(|p| self.index.get(&p).copied())
                    .collect()
            })
            .collect()
    }
    /// Tarjan 求强连通分量。返回 `(每个模块的 SCC 编号, 环列表)`。
    ///
    /// 环 = size > 1 的 SCC，或带自环的单点 SCC。列表内按模块下标排序，
    /// 保证同样的输入永远得到同样的顺序（golden test 依赖这点）。
    fn compute_sccs(&self) -> (Vec<usize>, Vec<Vec<usize>>) {
        let adj = self.adjacency();
        let n = adj.len();
        let mut t = Tarjan {
            index: vec![u32::MAX; n],
            low: vec![0; n],
            on_stack: vec![false; n],
            stack: Vec::new(),
            next: 0,
            scc: vec![0; n],
            out: Vec::new(),
        };
        for v in 0..n {
            if t.index[v] == u32::MAX {
                t.dfs(&adj, v);
            }
        }

        let mut cycles = Vec::new();
        for comp in &t.out {
            let self_loop = adj[comp[0]].contains(&comp[0]);
            if comp.len() > 1 || self_loop {
                let mut c = comp.clone();
                c.sort_unstable();
                cycles.push(c);
            }
        }
        (t.scc, cycles)
    }

    /// **唯一**因为环而失败的情形：环里有"模块加载时必须执行"的代码。
    ///
    /// 现在 Rua 的顶层只有声明（`fn` / `struct` / `enum` / `trait` / `impl` / `use` / `mod`），
    /// 所以这条分支目前不可达 —— 它是给"以后加顶层 `let` / 全局初始化"留的闸门。
    /// 加顶层项时 `has_init_code` 会因为 match 不穷尽而编译失败，逼着先回答这个问题。
    fn check_init_cycles(&mut self, cycles: &[Vec<usize>]) {
        for cyc in cycles {
            let Some((bad, span)) = cyc
                .iter()
                .find_map(|&i| has_init_code(&self.modules[i].module).map(|s| (i, s)))
            else {
                continue;
            };
            let names: Vec<String> = cyc
                .iter()
                .map(|&i| self.modules[i].logical.clone())
                .collect();
            let others = names
                .iter()
                .filter(|n| **n != self.modules[bad].logical)
                .cloned()
                .collect::<Vec<_>>()
                .join("、");

            let diag = Diagnostic::error(
                format!(
                    "initialization cycle: `{}` and {others} depend on each other, and the cycle contains module initializer code",
                    self.modules[bad].logical
                ),
                span,
            )
            .with_note("every module in the cycle must run its initializer at load time, so no order can be defined")
            .with_note("move the initialization into a function called explicitly from the entry, or break the cycle");
            self.modules[bad].diagnostics.push(diag);
        }
    }

    fn visit(&mut self, logical: &str, importer: Option<usize>, span: Span) -> Dep {
        match self.state.get(logical) {
            Some(State::Done) => return Dep::Resolved,
            Some(State::Visiting) => {
                // 回到栈上的节点 = 找到了一个环。
                //
                // **这里不报错**：环本身合不合法，要等整张图加载完、算出 SCC
                // 之后才能判断（见 `check_init_cycles`）。DFS 阶段只知道"有环"，
                // 不知道环里有没有模块初始化代码。
                return Dep::Cycle;
            }
            None => {}
        }

        let src = match self.loader.load(logical) {
            Ok(s) => s,
            Err(rua_core::LoaderError::NotFound) => {
                // 宿主模块（`#[rua::module(name = "demo")]`）：没有脚本源码，但
                // `use demo::Codec;` 是合法引用 —— 名字都在宿主注册表里，不需要
                // 也不能去加载文件。算"已解析"，不建节点。
                if self.globals.has_module(logical) {
                    self.state.insert(logical.to_string(), State::Done);
                    return Dep::Resolved;
                }
                if let Some(i) = importer {
                    let rel = logical.replace('.', "/");
                    let path = format!("{rel}.rua");
                    // `std.x` 是内置模块：它没有文件，"期望文件 std/io.rua" 只会
                    // 把人领到错误的方向。真实原因是"这个构建没把它编进来"
                    // （`rua-std` 的 feature，ADR-037），诊断要这么说。
                    let builtin_ns = logical.starts_with("std.") && logical.split('.').count() == 2;
                    let mut d = if builtin_ns {
                        Diagnostic::error(
                            format!("module `{logical}` was not found: it is not compiled into this build"),
                            span,
                        )
                        .with_note(
                            "modules under `std` are gated by `rua-std` Cargo features (`string` / `std-time` / `io` / `thread` / `host-env`); a misspelled name also lands here",
                        )
                    } else {
                        Diagnostic::error(
                            format!("module `{logical}` was not found (expected the file {path})"),
                            span,
                        )
                        .with_note("check the `use` path, or make sure the file is under the loader root")
                    };
                    // Rust 用户的肌肉记忆是 `mod.rs`，这里给一条能直接照做的提示
                    if !builtin_ns && self.loader.exists(&format!("{logical}.mod")) {
                        d = d.with_note(format!(
                            "found `{rel}/mod.rua`: Rua has no `mod.rs` — rename it to `{rel}.rua` and keep the directory for submodules"
                        ));
                    }
                    self.modules[i].diagnostics.push(d);
                }
                return Dep::Missing;
            }
            Err(rua_core::LoaderError::Io(e)) => {
                if let Some(i) = importer {
                    self.modules[i].diagnostics.push(Diagnostic::error(
                        format!("failed to read module `{logical}`: {e}"),
                        span,
                    ));
                }
                return Dep::Missing;
            }
            Err(rua_core::LoaderError::Refused(why)) => {
                if let Some(i) = importer {
                    self.modules[i].diagnostics.push(Diagnostic::error(
                        format!("refused to load module `{logical}`: {why}"),
                        span,
                    ));
                }
                return Dep::Missing;
            }
        };

        self.state.insert(logical.to_string(), State::Visiting);

        let t_parse = Clock::now();
        let (mut module, bag) = rua_syntax::parse_source(&src.text);
        self.parse_ns += t_parse.ns();

        // `crate::` / `self::` / `super::` 一次性折成绝对路径（ADR-078）：
        // 后面所有环节（`use`、表达式、类型、模式）只处理绝对路径。
        rua_syntax::paths::absolutize(&mut module, logical, &self.root);

        // 先只收集符号，语义检查等依赖到齐后统一做（见 `analyze_all`）。
        let file = self.loader.display_path(logical);
        let start = self.modules.len();
        let idx = self.push_module(
            logical.to_string(),
            module,
            src.text,
            file,
            false,
            None,
            true,
            false,
            bag.into_items(),
        );

        // 内联模块与 `mod a;` 在这里变成真正的模块节点，和文件模块同构（ADR-078）
        self.expand_inline(idx);

        // 本文件新登记的所有模块（父 + 子）的 `use` 都要处理。visit 期间还会
        // 追加模块（依赖），所以用下标 while 而不是 for —— `start..` 覆盖到
        // 本次新登记的全部节点。
        let mut i = start;
        while i < self.modules.len() {
            let cur = self.modules[i].logical.clone();
            let uses = self.uses_of(i);
            for u in uses {
                let m = self.probe(&u, &cur);
                if self.is_loaderless_builtin(&m) {
                    continue;
                }
                // 先把"模块部分"拉进来：它解析完会登记自己的内联子模块，
                // 那时 `use a::b` 里的 `b` 才算得出是不是模块，所以要再探一次。
                if !self.state.contains_key(&m) {
                    self.visit(&m, Some(i), u.span);
                }
                let m2 = self.probe(&u, &cur);
                if m2 != m && !self.state.contains_key(&m2) {
                    self.visit(&m2, Some(i), u.span);
                }
            }
            i += 1;
        }

        self.state.insert(logical.to_string(), State::Done);
        Dep::Resolved
    }
    /// 构造某个模块分析时可见的外部符号表。
    ///
    /// 依赖、子树、祖先链和 `use` 通配都在这里合并；主分析循环和
    /// `const` 预求值共用这一份，保证两处可见性规则不会漂移。
    fn external_for(&self, idx: usize, globals: &ExternalSymbols) -> (ExternalSymbols, bool) {
        let cur = self.modules[idx].logical.clone();
        let deps: Vec<String> = self
            .uses_of(idx)
            .into_iter()
            .map(|u| self.probe(&u, &cur))
            .filter(|p| !self.is_loaderless_builtin(p))
            .collect();

        let mut ext = ExternalSymbols::default();
        ext.absorb_globals(globals);
        // 标准库 prelude：`Result` / `Ok` / `Err` 对所有模块可见。
        //
        // 走 `export_into` 而不是依赖某个模块 `use` 了它 —— 它们是语言级的
        // 名字，不是"某个模块的导出"。`prelude` 里也登记 `Result`，让
        // 「无需 use 即可见的类型名」这条判定认得它。
        if let Some(&i) = self.index.get("std.result") {
            export_into("std.result", &self.modules[i].symbols, &mut ext, true, true);
        }
        ext.prelude.insert("Result".to_string());
        let mut complete = true;
        for dep in &deps {
            match self.index.get(dep).map(|i| *i) {
                Some(dep_idx) => self.export_subtree(dep_idx, idx, &mut ext, true),
                // 依赖没加载成功：不能断言"外部名字不存在"，退化为 warning 档
                None => complete = false,
            }
        }
        // `use super::*;` / `use self::*;` / `use crate::*;`：把那个模块的
        // **整棵子树**（pub 的）并进来。祖先自己的项上面已经并过，这条补的是
        // "祖先的子树"（`super::*` 之后 `c::f` 才能落到 `a::c::f`）。
        for u in self.uses_of(idx) {
            if !u.glob {
                continue;
            }
            let m = self.probe(&u, &cur);
            if let Some(&gi) = self.index.get(&m) {
                self.export_subtree(gi, idx, &mut ext, true);
            }
        }
        // 本模块**自己的子树**（`mod a { ... }`）天然在作用域里：
        // 同一份文件里 `a::f()` 不该还要先 `use self::a;`。
        self.export_children(idx, &mut ext);
        // 祖先链：子模块能看见父模块的私有项（无 `pub` = 当前模块 + 后代可见）。
        // 反过来不成立 —— 父看不见子私有的那一半由"只导出子树里带 `pub` 的"保证。
        //
        // 除了祖先自己的项，还要并**祖先的子树**（只 pub）：`a/b.rua` 里写
        // `super::c::f` 指的是 `a.c::f`，c 从 b 看是可见的（声明处 `a` 是 b 的祖先）。
        let mut p = self.modules[idx].parent;
        while let Some(pi) = p {
            export_into(
                &self.modules[pi].logical,
                &self.modules[pi].symbols,
                &mut ext,
                false,
                true,
            );
            for c in self.children_of(pi) {
                if c != idx {
                    self.export_subtree(c, idx, &mut ext, false);
                }
            }
            p = self.modules[pi].parent;
        }
        // `use` 的名字解析要知道"哪些是模块"：`use a::b;` 的 b 是模块还是项靠它判。
        // 只放**可见**的模块：`mod b` 没写 `pub` 时 `a::b` 不算模块（ADR-078 补遗），
        // 那些名字单独记一份，诊断才能说"是私有的"而不是"没有"。
        ext.modules = self
            .index
            .iter()
            .filter(|&(_, &i)| self.module_visible(i, idx))
            .map(|(k, _)| k.clone())
            .collect();
        ext.private_modules = self
            .index
            .iter()
            .filter(|&(_, &i)| !self.module_visible(i, idx))
            .map(|(k, _)| k.clone())
            .collect();
        ext.root = self.root.clone();
        ext.assume_complete = complete;
        ext.impls = self
            .modules
            .iter()
            .flat_map(|m| m.symbols.impls.iter())
            .map(|i| (i.trait_name.clone(), i.target.clone()))
            .collect();
        (ext, complete)
    }

    /// 常量跨模块求值的不动点预计算。
    ///
    /// 模块之间通过 `use`、`mod` 子树和祖先链互相可见，所以"谁先求值"不能只靠
    /// 线性拓扑序：内联子模块引用父常量、父模块引用子模块 `pub const` 都合法。
    /// 这里先反复跑只取常量的分析遍，直到没有新的常量值产生；诊断丢弃，
    /// 主分析阶段重新分析并只报一次错。没有常量的程序直接跳过，零额外开销。
    fn pre_resolve_consts(&mut self, globals: &ExternalSymbols) {
        let total: usize = self.modules.iter().map(|m| m.symbols.consts.len()).sum();
        if total == 0 {
            return;
        }
        for _ in 0..=total {
            let mut changed = false;
            for idx in 0..self.modules.len() {
                if self.modules[idx].symbols.consts.is_empty() {
                    continue;
                }
                let (ext, _) = self.external_for(idx, globals);
                let (symbols, _types, _diags) = analyze_parts(
                    &self.modules[idx].module,
                    &ext,
                    &self.modules[idx].logical,
                );
                for (name, info) in symbols.consts {
                    if let Some(old) = self.modules[idx].symbols.consts.get_mut(&name) {
                        // 含 `None` 的初始化表达式不能因为外部模块暂时没求出来
                        // 就改动已有结果；只接收求值成功的新值。
                        if info.value.is_some() && old.value != info.value {
                            old.value = info.value;
                            old.ty = info.ty;
                            changed = true;
                        }
                    }
                }
            }
            if !changed {
                break;
            }
        }
    }

    /// 依赖齐了之后再逐模块做语义检查。
    fn analyze_all(&mut self, globals: &ExternalSymbols) {
        let t_all = Clock::now();
        // 全程序的 impl 表先算出来：`impl A for T` 可以写在第三个模块里，
        // 只看直接依赖会漏，漏了就会对合法代码报错（§3.6.1）。
        let program_impls: Vec<(Option<String>, String)> = self
            .modules
            .iter()
            .flat_map(|m| m.symbols.impls.iter())
            .map(|i| (i.trait_name.clone(), i.target.clone()))
            .collect();

        // 先把跨模块常量值求出来，后续分析才能在不同形状的模块依赖里
        // （依赖 / 内联子模块 / 祖先）都直接看到已内联的值。
        self.pre_resolve_consts(globals);

        // 按拓扑序检查：被依赖的模块先分析，诊断归属和模块初始化顺序无关。
        for idx in self.order.clone() {
            let (mut ext, _complete) = self.external_for(idx, globals);
            ext.impls = program_impls.clone();

            let (symbols, types, diags) =
                analyze_parts(&self.modules[idx].module, &ext, &self.modules[idx].logical);
            self.modules[idx].symbols = symbols;
            self.modules[idx].types = types;

            // 只过滤**这一段**（分析期）的 error。语法错误是模块加载时就进
            // `diagnostics` 的，它们留着，`--no-check` 不会把半截 AST 放过去。
            let start = self.modules[idx].diagnostics.len();
            self.modules[idx].diagnostics.extend(diags);
            if !self.opts.check {
                let mut added = self.modules[idx].diagnostics.split_off(start);
                added.retain(|d| d.severity != crate::Severity::Error);
                self.modules[idx].diagnostics.extend(added);
            }
        }

        // 跨模块 impl 冲突是全图唯一的 O(n²) 扫描；关检查时它没有意义（报出来也没人看）
        if self.opts.check {
            self.check_cross_module_impls();
        }
        self.analyze_ns += t_all.ns();
    }

    /// 同一个 `(trait, 类型)` 只能有一个 `impl`，写在哪个模块都一样。
    ///
    /// 单模块内的重复在 `collect_impl` 里就拦下了，这里只负责跨模块那一半：
    /// 两侧的 target 都过 [`qualify_name`]（`use` 别名、`mod` 前缀一并解析），
    /// 全名相同才算撞。判定放在图这一层是因为只有它同时看得见所有模块的
    /// `use` 表 —— 单模块分析时 `Vec2` 到底指哪个 `Vec2` 还没有答案。
    fn check_cross_module_impls(&mut self) {
        // 跨模块 impl 的目标一定是 `use` 进来的名字，`known` 用不上
        let known = KnownTypes::default();
        let mut seen: HashMap<(Option<String>, String), String> = HashMap::new();
        let mut out: Vec<(usize, Vec<Diagnostic>)> = Vec::new();

        // 先登记"impl 就写在类型自己模块里"的那些：它们是正主，不管加载
        // 顺序都该占位，不然报错会挂在定义方头上。
        let mut entries: Vec<(usize, String, Option<String>, String, Span)> = Vec::new();
        for idx in 0..self.modules.len() {
            let logical = self.modules[idx].logical.clone();
            let qual = logical.replace('.', "::");
            for i in &self.modules[idx].symbols.impls {
                let name =
                    |n: &str| qualify_name(n, &qual, "", &self.modules[idx].symbols, &known);
                let target = name(&i.target);
                let tr = i.trait_name.as_deref().map(name);
                let owned = if qual.is_empty() {
                    true
                } else {
                    target
                        .strip_prefix(&qual)
                        .is_some_and(|rest| rest.starts_with("::"))
                };
                entries.push((idx, logical.clone(), tr, target, i.span));
                if owned {
                    let e = entries.last().unwrap();
                    seen.insert((e.2.clone(), e.3.clone()), logical.clone());
                }
            }
        }

        // 再走一遍：不是正主的、又撞上已登记的，就是跨模块重复
        for (idx, logical, tr, target, span) in entries {
            let key = (tr, target);
            match seen.get(&key) {
                Some(prev) if prev != &logical => {
                    let what = match &key.0 {
                        Some(t) => format!("impl {t} for {}", key.1),
                        None => format!("impl {}", key.1),
                    };
                    let msg = format!("`{what}` is defined twice: `{prev}` already implements it");
                    match out.iter_mut().find(|(i, _)| *i == idx) {
                        Some((_, list)) => list.push(Diagnostic::error(msg, span)),
                        None => out.push((idx, vec![Diagnostic::error(msg, span)])),
                    }
                }
                Some(_) => {}
                None => {
                    seen.insert(key, logical);
                }
            }
        }

        for (idx, diags) in out {
            self.modules[idx].diagnostics.extend(diags);
        }
    }
}

/// 模块加载时是否要执行代码？要，返回第一条初始化项的 span。
///
/// **故意不写通配分支**：新增 `Item` 变体时这里会编译失败，逼着先回答
/// "它是不是模块加载时要执行的代码"。答错就是初始化顺序 bug，而那种 bug
/// 只在环出现时才现形，极难查。
fn has_init_code(module: &Module) -> Option<Span> {
    module.items.iter().find_map(|item| match item {
        Item::Use(_)
        | Item::Fn(_)
        | Item::Struct(_)
        | Item::Enum(_)
        | Item::Trait(_)
        | Item::Impl(_)
        | Item::Mod(_)
        | Item::TypeAlias(_)
        | Item::Const(_) => None,
    })
}

/// Tarjan 的工作状态。递归实现：模块图深度以百计，不会爆栈。
struct Tarjan {
    index: Vec<u32>,
    low: Vec<u32>,
    on_stack: Vec<bool>,
    stack: Vec<usize>,
    next: u32,
    scc: Vec<usize>,
    out: Vec<Vec<usize>>,
}

impl Tarjan {
    fn dfs(&mut self, adj: &[Vec<usize>], v: usize) {
        self.index[v] = self.next;
        self.low[v] = self.next;
        self.next += 1;
        self.stack.push(v);
        self.on_stack[v] = true;

        for &w in &adj[v] {
            if self.index[w] == u32::MAX {
                self.dfs(adj, w);
                self.low[v] = self.low[v].min(self.low[w]);
            } else if self.on_stack[w] {
                self.low[v] = self.low[v].min(self.index[w]);
            }
        }

        if self.low[v] == self.index[v] {
            let id = self.out.len();
            let mut comp = Vec::new();
            while let Some(w) = self.stack.pop() {
                self.on_stack[w] = false;
                self.scc[w] = id;
                comp.push(w);
                if w == v {
                    break;
                }
            }
            comp.sort_unstable();
            self.out.push(comp);
        }
    }
}

/// `std` 是内建命名空间，不落盘（设计文档 §6.1）。
///
/// `std.result.Result` 是"模块里的一个项"，不是模块 —— 放开的话
/// `use_module` 会把它当成最长前缀返回，`std.result` 就永远加载不上。
/// `std` 下有源码的模块（`std.math` 等）由 loader 认领；这张表只列**没有源码**
/// 的内建命名空间（符号来自 `ExternalSymbols` / VM 的内建）。
///
/// 以前这里是"任何两层 `std.x` 都算"，后果是没编进来的模块也"存在"：`use std::io`
/// 静默通过，等调用时才发现"未知函数"。默认面越缩越小（ADR-037 的 `no_std`），
/// 这个差别就越要紧 —— 没有的模块应该看起来就不存在，报"模块未找到"。
fn is_builtin_namespace(logical: &str) -> bool {
    matches!(logical, "std" | "std.module" | "std.gc" | "std.reflect")
}

/// 把一个模块导出的东西并进外部表。
///
/// `only_pub = true`：只导出带 `pub` 的，其余记进 `ModuleExports.private`，
/// 好让引用方报"是私有的"而不是"不存在"。
/// `only_pub = false`：整份导出（给"后代可见父私有"用，ADR-078）。
///
/// `logical` 是模块逻辑名（`game.entity`，点分隔）；写进名字表时用 `::`，
/// 所以 `game.entity` 里的 `f` 全名是 `game::entity::f` —— 和源码里的写法一致。
fn export_into(logical: &str, sym: &Symbols, into: &mut ExternalSymbols, only_pub: bool, bare: bool) {
    let q = logical.replace('.', "::");
    let is_pub = |name: &String| !only_pub || sym.pub_names.contains(name);
    let mut face = ModuleExports::default();

    let all_names = sym
        .structs
        .keys()
        .chain(sym.enums.keys())
        .chain(sym.traits.keys())
        .chain(sym.functions.keys())
        .chain(sym.consts.keys());
    for name in all_names {
        if is_pub(name) {
            face.names.insert(name.clone());
        } else {
            face.private.insert(name.clone());
            into.private.insert(name.clone());
        }
    }
    into.exports.insert(logical.to_string(), face);

    for (name, info) in &sym.structs {
        // 字段表不做 `pub` 过滤：跨模块 `geo::Vec2 { .. }` 已经在用，
        // 字段类型得跟着走，否则 `p.x` 在别的模块里推不出类型。
        if bare {
            into.fields.insert(name.clone(), info.fields.clone());
        }
        into.fields
            .insert(format!("{q}::{name}"), info.fields.clone());
        if is_pub(name) {
            if bare {
                into.structs.insert(name.clone(), info.span);
            }
            into.structs.insert(format!("{q}::{name}"), info.span);
        }
    }
    for i in &sym.impls {
        for m in &i.methods {
            let key = format!("{}::{}", i.target, m.name);
            if bare {
                into.methods.insert(key.clone(), m.clone());
            }
            into.methods.insert(format!("{q}::{key}"), m.clone());
        }
    }
    for (name, info) in &sym.enums {
        if is_pub(name) {
            if bare {
                into.structs.insert(name.clone(), info.span);
                into.enums.insert(name.clone(), info.clone());
            }
            into.structs.insert(format!("{q}::{name}"), info.span);
            // 变体表要跟着走：只留名字的话，`Result::Ok(x)` 在引用方模块里
            // 只是"未知的名字"，match 也认不出变体。
            into.enums.insert(format!("{q}::{name}"), info.clone());
        }
    }
    for (name, info) in &sym.traits {
        if is_pub(name) {
            if bare {
                into.traits.insert(name.clone(), info.clone());
            }
            into.traits.insert(format!("{q}::{name}"), info.clone());
        }
    }
    for (name, sig) in &sym.functions {
        if is_pub(name) {
            if bare {
                into.fns.insert(name.clone(), sig.clone());
            }
            // 全名键：`geo::mk(1)` 的返回类型靠它
            into.fns.insert(format!("{q}::{name}"), sig.clone());
        }
    }
    for (name, info) in &sym.consts {
        if is_pub(name) && info.value.is_some() {
            if bare {
                into.consts.insert(name.clone(), info.clone());
            }
            into.consts.insert(format!("{q}::{name}"), info.clone());
        }
    }
}