//! 指令发射：AST → `Function`。
//!
//! 三条纪律，全部来自设计文档 §8：
//!
//! 1. **槽号 = 变量**（§8.4）。v1 不做复用分析：变量占一个槽一直到函数结束，
//!    临时值用"栈式归还"（`free_to`）复用，所以 `frame_slots` 是历史最高水位。
//!    代价是最坏 2~3 倍槽位，换来的是槽号能直接对回源码变量 —— 调试时省一半时间。
//! 2. **调用点 = 寄存器窗口**（§8.3）。实参就摆在 `dst+1..dst+argc`，
//!    `Call` 之后那个窗口就是被调帧的 `r0..`。所以参数槽号必须等于参数序号。
//! 3. **跳转是相对的、以指令条数为单位**。`ip` 在取指后已经指向下一条，
//!    所以 `rel = target - (at + 1)`。

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::LazyLock;

use rua_analysis::{AnalyzedProgram, LoadedModule, ModuleGraph, TyRef, TypeTable};
use rua_bytecode::{
    CompileError, Const, ConstantPool, Function, Instr, Op, SlotType, Unit, call_builtin,
    call_host, unit::LineEntry,
};

use crate::HostSig;
use rua_syntax::Span;

/// 没有句柄构造器的空表。
///
/// 单文件编译（`compile_program_with`）拿不到 `ExternalSymbols`，所以那边
/// 一律"句柄构造不了"。模块图那条路走真实的表。
static NO_HANDLE_CTORS: LazyLock<HashMap<String, rua_analysis::HandleCtor>> =
    LazyLock::new(HashMap::new);
use rua_syntax::ast::{
    BinOp, Block, Expr, ExprKind, FnDecl, MatchArm, Param, Path, Pattern, PatternKind, Stmt,
    StrPiece, UnOp,
};
use rua_syntax::lexer::Lit;

/// 函数表：**全局下标** + 本模块可见名。
///
/// `Call` 的 `aux` 存的是整个 `Unit` 函数数组的下标，所以跨模块编译时每个模块
/// 拿到的是一张"本模块可见的短名 → 全局下标"的小表，外加一张全程序的
/// `(模块路径, 原名) → 全局下标` 表用来解析 `a::foo` 这种限定调用。
///
/// 为什么不把模块与函数编码进指令：调用点是热路径，一次查表就够，且这样
/// `Unit` 仍然是扁平函数数组，VM 不需要认识模块。
pub struct FnIndex {
    visible: Arc<HashMap<String, usize>>,
    /// 全程序函数表。`Arc` 共享：每个 job 只克隆引用计数，不复制整张表 ——
    /// 原来这里是 `by_module.clone()`，N 个 job 各复制 N 条，编译期 O(N²)。
    by_module: Arc<HashMap<(String, String), usize>>,
    /// 本模块的 `类型::方法 → 下标`。让 `Player::take(p, 30)` 这种写法可用 ——
    /// 方法就是普通函数，只是第一个参数恰好是接收者。
    methods: Arc<HashMap<String, usize>>,
    /// `use` 绑定的模块别名 → 逻辑名（`math` → `std.math`）。
    ///
    /// `by_module` 的键是**逻辑名**（`std.math`），而源码里写的是 `use std::math;`
    /// 之后的 `math::sqrt`。少了这张表，跨模块的限定调用一律落到"未知函数" ——
    /// 老注释里那句"`use b::odd` 编出来就是未知函数，这是 M2 的阶段缺口"说的
    /// 就是这件事。补上别名之后，缺口只剩"没 `use` 就写全路径"这种用户错误。
    aliases: HashMap<String, String>,
    /// 当前模块的逻辑名。`b::g` 写在模块 `a` 里指的是 `a.b` 的 `g` ——
    /// 相对路径要先补上自己这一层再查 `by_module`。
    module: String,
}

impl FnIndex {
    /// 单模块：所有函数都可以裸调（既有行为）。
    fn single(names: impl Iterator<Item = String>) -> Self {
        let mut visible = HashMap::new();
        for (i, name) in names.enumerate() {
            visible.insert(name, i);
        }
        Self {
            visible: Arc::new(visible),
            by_module: Arc::new(HashMap::new()),
            methods: Arc::new(HashMap::new()),
            aliases: HashMap::new(),
            module: String::new(),
        }
    }

    /// 解析一个调用/函数引用目标。
    ///
    /// 三种形态，按顺序试：
    /// 1. 单段 = 本模块短名（本模块函数或 `use a::foo` 引入的）
    /// 2. 多段 = 限定名。从最长的模块前缀开始试（`a::Player::take` 要能落到
    ///    `模块 a` 的 `Player::take`），逐段缩短
    /// 3. 落到本模块的 `类型::方法`（`Player::take`）
    fn resolve(&self, path: &Path) -> Option<usize> {
        let n = path.segments.len();
        if n == 1 {
            let name = path.last();
            if let Some(&i) = self.visible.get(name) {
                return Some(i);
            }
            // `mod a { fn f() {} }` 展平后注册成 `a::f`，mod 内裸调 `f()` 走这条：
            // 按末段唯一匹配。两个候选 = 歧义，返回 None 让调用方报错（该写全限定）。
            let mut hit: Option<usize> = None;
            for (k, &v) in self.visible.iter() {
                if k.rsplit("::").next() != Some(name) {
                    continue;
                }
                match hit {
                    None => hit = Some(v),
                    Some(h) if h == v => {}
                    Some(_) => return None,
                }
            }
            return hit;
        }
        for k in (1..n).rev() {
            let module = path.segments[..k].join("::");
            let local = path.segments[k..].join("::");
            // 逻辑名的段分隔是 `.`（`std.math`），源码里写的是 `::`。
            // 别名只有 `use std::math;` 这种"绑模块名"的形态才存在；
            // 没绑过就按逻辑名自己试试（`use a::b::f;` 之后仍可写 `a::b::f` 吗？
            // 不行 —— 那种写法要求 `a::b` 被绑过，所以这里查不到就真没有）。
            let logical = self
                .aliases
                .get(&module)
                .cloned()
                .unwrap_or_else(|| module.replace("::", "."));
            if let Some(&idx) = self.by_module.get(&(logical.clone(), local.clone())) {
                return Some(idx);
            }
            // 相对路径：`b::g` 在模块 `a` 里是 `a.b` 的 `g`
            if !self.module.is_empty() {
                let rel = format!("{}.{}", self.module, logical);
                if let Some(&idx) = self.by_module.get(&(rel, local)) {
                    return Some(idx);
                }
            }
        }
        self.methods.get(&path.segments.join("::")).copied()
    }
}

/// 编译整个模块（单模块入口，保持既有行为）。
pub fn compile_program(program: &AnalyzedProgram) -> Result<Unit, CompileError> {
    compile_program_with(program, &[], &[])
}

/// 带宿主函数表的单模块编译。
///
/// `hosts` 里的名字在调用点会被解析成 `call_host`（`aux` 带 [`HOST_BIT`]），
/// 运行期由 `Vm::register` 挂上的实现接住。名字表**顺序即编号**，所以它同时
/// 决定 `Unit::hosts`。
pub fn compile_program_with(
    program: &AnalyzedProgram,
    host_sigs: &[HostSig],
    type_methods: &[(&'static str, &'static str)],
) -> Result<Unit, CompileError> {
    let hosts: Vec<&'static str> = host_sigs
        .iter()
        .map(|h| &*Box::leak(h.name.clone().into_boxed_str()))
        .collect();
    // 1. 收集有函数体的函数；impl 方法按 `Type::method` 命名（与类型标注表一致）
    let mut decls: Vec<(String, &FnDecl, bool)> = Vec::new();
    for item in &program.module.items {
        match item {
            rua_syntax::ast::Item::Fn(f) if f.body.is_some() => {
                decls.push((f.name.clone(), f, false));
            }
            rua_syntax::ast::Item::Impl(i) => {
                for f in &i.fns {
                    if f.body.is_some() {
                        decls.push((
                            format!("{}::{}", i.target, f.name),
                            f,
                            f.params.first().is_some_and(|p| p.name == "self"),
                        ));
                    }
                }
            }
            _ => {}
        }
    }

    let index = FnIndex::single(decls.iter().map(|(n, _, _)| n.clone()));

    // 单模块没有模块前缀，但 `Type::method` 仍要能限定调用
    let mut index = index;
    for (i, (name, _, _)) in decls.iter().enumerate() {
        if name.contains("::") {
            Arc::make_mut(&mut index.methods).insert(name.clone(), i);
        }
    }

    // 类型表与函数表同一套下标规则，只是单模块时逻辑路径为空
    let mut by_module = HashMap::new();
    for (i, (name, _, _)) in decls.iter().enumerate() {
        by_module.insert((String::new(), name.clone()), i);
    }
    let (types, mut names) = crate::types::build(&[("", &program.symbols)], &by_module)?;
    intern_builtin_methods(&mut names);
    for (_, m) in type_methods {
        names.intern(m);
    }

    let escaped = scan_value_paths(decls.iter().map(|(n, d, hs)| (n.as_str(), *d, *hs)));
    let needs_entry = |name: &str, has_self: bool| {
        has_self
            || name
                .rsplit("::")
                .next()
                .is_some_and(|s| escaped.iter().any(|e| e == s))
    };

    // 2. 逐个编译
    let mut functions = Vec::with_capacity(decls.len());
    let mut lambda_buffer: Vec<Function> = Vec::new();
    for (name, decl, has_self) in &decls {
        let (mut f, mut lambdas, fixups) = compile_fn(
            name,
            decl,
            *has_self,
            needs_entry(name, *has_self),
            &index,
            &program.types,
            &types,
            &names,
            &program.symbols,
            &program.symbols.aliases,
            host_sigs,
            type_methods,
            &NO_HANDLE_CTORS,
        )?;
        let base = decls.len() + lambda_buffer.len();
        for (cidx, k) in fixups {
            f.consts
                .set(cidx, rua_bytecode::Const::Func((base + k) as u32));
        }
        patch_nested_lambdas(&mut lambdas, base);
        lambda_buffer.extend(lambdas.into_iter().map(|l| l.func));
        functions.push(Arc::new(f));
    }
    for l in lambda_buffer {
        functions.push(Arc::new(l));
    }

    Ok(Unit {
        name: "module".to_string(),
        functions,
        symbols: names.into_vec(),
        types: types.descs,
        hosts,
    })
}

/// 编译整个模块图（跨模块联合编译）。
///
/// **为什么必须整图编**：`Call` 存的是 `Unit` 内的函数下标，而且调用可以指向
/// 任何一个已加载模块里的 `pub fn`。只编入口模块的话，`use b::odd` 编出来就是
/// "未知函数"——这正是 M2 的阶段缺口。
///
/// 命名规则：`Function.name` 用 `模块路径::函数名`（`game.entity::spawn`），
/// 好处是反汇编和运行时错误能直接看出函数属于谁；下标表另存，指令里不留模块。
/// `array` / `dict` 的方法名。它们没有 `impl`，符号表建好后又是只读的，
/// 所以必须在两个编译入口里各登记一次。
///
/// **加内建方法时同步这里**，否则报"方法名不在符号表里"。
///
/// `next` 不是 `array` / `dict` 的方法，但动态 `for`（类型未知时）要用这个
/// 名字去查接收者的 descriptor，所以也得在表里留一个符号（ADR-036）。
const BUILTIN_METHODS: &[&str] = &[
    "len",
    "push",
    "pop",
    "contains",
    "insert",
    "remove",
    "has",
    "keys",
    "values",
    // `d.get(k, default)`（ADR-080）：键不在给默认值，不插入
    "get",
    "next",
    // `std.string` 的方法形式（ADR-037）：`"a,b".split(",")`。
    // 名字在这里登记一次，`rua-std` 的 `install` 负责挂实现 —— 两边缺一边
    // 都是"编译能过、运行报没有这个方法"。没开 `string` feature 时这几个
    // 名字照样 intern：多一个符号无害，而挂不上实现会在运行期说清楚。
    "split",
    "join",
    "trim",
    "starts_with",
    "ends_with",
    "index_of",
    "replace",
    "repeat",
    "to_upper",
    "to_lower",
    // `s.substr(1, 3)`（ADR-042）
    "substr",
    "parse_int",
    "parse_float",
    // `int` 上的方法（ADR-043）：`x.abs()` / `x.clamp(0, 255)` / `x.to_string()`
    "abs",
    "clamp",
    "min",
    "max",
    "to_string",
    "to_float",
    // `float` 上的方法：同一批名字在两边的类型上各挂一份（`1.5.abs()`）
    "floor",
    "ceil",
    "round",
    "sqrt",
    "to_int",
    // `array.slice(1, 2)`（ADR-043）
    "slice",
    // `xs.map(f)` / `xs.filter(f)` / `xs.sort()`（ADR-044）
    "map",
    "filter",
    "sort",
    // `xs.for_each(f)`：只要副作用，不要结果（ADR-088 覆盖扩展）
    "for_each",
    // `xs.sort_by(key)`（ADR-080）
    "sort_by",
    // `"a\nb".split_lines()`（ADR-044）
    "split_lines",
    // `s.count(",")`：不分配地数出现次数（ADR-086）
    "count",
    // `xs.flat_map(f)` / `xs.reduce(init, f)`（ADR-086）
    "flat_map",
    "reduce",
    // `d.entries()` / `d.merge(other)`（ADR-086）
    "entries",
    "merge",
    // `ps.to_column()` / `c.to_array()`：行式与列式互转（ADR-090）
    "to_column",
    "to_array",
    // `c.update(|p| { p.hp = p.hp - d })`：列的就地字段更新（ADR-093）
    "update",
];

/// `for` 每轮怎么调 `next`。
///
/// 静态类型是具名 struct 时方法下标编译期就定下来了（`Static`）；类型未知时
/// 只能带着方法名去运行期查接收者的 descriptor（`Dynamic`，ADR-036）。
#[derive(Clone, Copy)]
enum NextCall {
    Static(usize),
    Dynamic(rua_core::span::SymbolId),
}

fn intern_builtin_methods(names: &mut crate::types::Names) {
    for m in BUILTIN_METHODS {
        names.intern(m);
    }
}

/// 字段 descriptor 里的 `Kind` 就是运行期表示，反推回静态类型只对内建类型
/// 有意义；`Object` 之外的复合类型（`Future` 之类）一律不猜。
fn ty_of_kind(k: rua_core::Kind) -> Option<rua_analysis::Ty> {
    use rua_analysis::Ty;
    use rua_core::Kind;
    Some(match k {
        Kind::None => Ty::None,
        Kind::Bool => Ty::Bool,
        Kind::Int => Ty::Int,
        Kind::Float => Ty::Float,
        Kind::Number => Ty::Number,
        Kind::Str => Ty::Str,
        Kind::Array => Ty::Array,
        Kind::Dict => Ty::Dict,
        Kind::Object => Ty::Object,
        Kind::Func | Kind::Closure => Ty::Func(None),
        Kind::Type => Ty::Type,
        // `Future` 是运行期才定内层的东西，不猜（ADR-067）。
        Kind::Future => return None,
        // `Host` 也是：静态类型是 `#[rua::handle]` 的那个脚本名，而这里只拿到
        // "是个句柄"，具体是哪个宿主类型要回查 `ExternalSymbols`。
        Kind::Host => return None,
        // `Bytes` 同理：脚本侧的静态类型是宿主给的 `buffer`，这里只知道"是块缓冲"。
        Kind::Bytes => return None,
        // `Column` 也一样：只知道"是个列组"，元素类型要由列组自己的 descriptor 说。
        Kind::Column => return None,
    })
}

/// 全程序扫描：哪些名字**被当成值用过**（`let g = f`、`#{k: f}`、`arr.push(f)`）。
///
/// 这是 [`FnCompiler::entry_checks`] 的判定依据（ADR-041）。只有逃逸出去的
/// 函数才可能在"编译期看不见类型"的调用点被调用，入口检查才有东西可查；
/// 其余函数的实参类型在每个 `Call` 处都已经查过（ADR-032），入口再查纯属
/// 给每次调用白加一条指令 —— `03_call` 实测 +25%。
///
/// 只记路径**末段**：跨模块 `use b::odd` 之后写的是裸名 `odd`，末段对得上。
/// 同名变量会被误记成"逃逸"，代价只是多插一条检查，不会漏。
fn scan_value_paths<'a>(decls: impl Iterator<Item = (&'a str, &'a FnDecl, bool)>) -> Vec<String> {
    let mut out = std::collections::HashSet::new();
    for (_, d, _) in decls {
        if let Some(b) = &d.body {
            walk_block(b, &mut out);
        }
    }
    out.into_iter().collect()
}

fn walk_block(b: &Block, out: &mut std::collections::HashSet<String>) {
    for s in &b.stmts {
        match s {
            Stmt::Let(l) => walk_expr(&l.value, true, out),
            Stmt::Value { expr, .. } => walk_expr(expr, true, out),
        }
    }
}

fn walk_expr(e: &Expr, value: bool, out: &mut std::collections::HashSet<String>) {
    match &e.kind {
        // `await` 不改名字的可见性：它包住的还是那个表达式（ADR-067）。
        ExprKind::Await(inner) => walk_expr(inner, value, out),
        ExprKind::Path(p) => {
            if value {
                if let Some(last) = p.segments.last() {
                    out.insert(last.clone());
                }
            }
        }
        ExprKind::Lit(_)
        | ExprKind::Int(_)
        | ExprKind::Float(_)
        | ExprKind::Str(_)
        | ExprKind::SelfValue
        | ExprKind::Continue => {}
        ExprKind::Interp(pieces) => {
            for p in pieces {
                if let StrPiece::Expr(x) = p {
                    walk_expr(x, true, out);
                }
            }
        }
        ExprKind::Unary { rhs, .. } => walk_expr(rhs, true, out),
        ExprKind::Binary { lhs, rhs, .. } => {
            walk_expr(lhs, true, out);
            walk_expr(rhs, true, out);
        }
        ExprKind::Assign {
            target, value: v, ..
        } => {
            walk_expr(target, true, out);
            walk_expr(v, true, out);
        }
        ExprKind::Range { start, end, .. } => {
            if let Some(x) = start {
                walk_expr(x, true, out);
            }
            if let Some(x) = end {
                walk_expr(x, true, out);
            }
        }
        ExprKind::Field { obj, .. } => walk_expr(obj, true, out),
        ExprKind::Index { obj, index } => {
            walk_expr(obj, true, out);
            walk_expr(index, true, out);
        }
        // 被调位置上的路径是**调用**，不是取值 —— 这正是本扫描要区分的东西
        ExprKind::Call { callee, args } => {
            walk_expr(callee, false, out);
            for a in args {
                walk_expr(a, true, out);
            }
        }
        ExprKind::MethodCall { recv, args, .. } => {
            walk_expr(recv, true, out);
            for a in args {
                walk_expr(a, true, out);
            }
        }
        ExprKind::StructLit { fields, .. } => {
            for f in fields {
                walk_expr(&f.value, true, out);
            }
        }
        ExprKind::Array(xs) => {
            for x in xs {
                walk_expr(x, true, out);
            }
        }
        ExprKind::Block(b) => walk_block(b, out),
        ExprKind::If { cond, then, else_ } => {
            walk_expr(cond, true, out);
            walk_block(then, out);
            if let Some(x) = else_ {
                walk_expr(x, true, out);
            }
        }
        ExprKind::Match { scrutinee, arms } => {
            walk_expr(scrutinee, true, out);
            for a in arms {
                if let Some(g) = &a.guard {
                    walk_expr(g, true, out);
                }
                walk_expr(&a.body, true, out);
            }
        }
        ExprKind::While { cond, body } => {
            walk_expr(cond, true, out);
            walk_block(body, out);
        }
        ExprKind::Loop { body } => walk_block(body, out),
        ExprKind::For { iter, body, .. } => {
            walk_expr(iter, true, out);
            walk_block(body, out);
        }
        ExprKind::Return(x) | ExprKind::Break(x) => {
            if let Some(x) = x {
                walk_expr(x, true, out);
            }
        }
        ExprKind::Dict(kv) => {
            for (k, v) in kv {
                walk_expr(k, true, out);
                walk_expr(v, true, out);
            }
        }
        ExprKind::Closure { body, .. } => walk_expr(body, true, out),
        ExprKind::Try(x) => walk_expr(x, true, out),
        ExprKind::Cast { expr, .. } => walk_expr(expr, true, out),
        ExprKind::Has { expr, .. } => walk_expr(expr, true, out),
    }
}

/// 收集匿名函数体里出现的单段名字（含 `self`），用于决定捕获谁（ADR-082）。
///
/// 和 [`walk_expr`] 的区别只有一个：**被调位置上的路径也算**。`f(x)` 里的 `f`
/// 可能是个外层局部变量（函数值），它不捕获就调不到；而 `walk_expr` 在那里
/// 刻意跳过，因为"被调 = 具名函数"是它自己的判定前提。
///
/// 不区分作用域，也不排除函数体自己 `let` 出来的名字 —— 见
/// [`FnCompiler::captures_of`] 里"过近似为什么安全"。
fn capture_names(e: &Expr, out: &mut std::collections::BTreeSet<String>) {
    match &e.kind {
        ExprKind::Await(inner) => capture_names(inner, out),
        ExprKind::Path(p) => {
            if let Some(last) = p.segments.last() {
                out.insert(last.clone());
            }
        }
        ExprKind::SelfValue => {
            out.insert("self".to_string());
        }
        ExprKind::Lit(_)
        | ExprKind::Int(_)
        | ExprKind::Float(_)
        | ExprKind::Str(_)
        | ExprKind::Continue => {}
        ExprKind::Interp(pieces) => {
            for p in pieces {
                if let StrPiece::Expr(x) = p {
                    capture_names(x, out);
                }
            }
        }
        ExprKind::Unary { rhs, .. } => capture_names(rhs, out),
        ExprKind::Binary { lhs, rhs, .. } => {
            capture_names(lhs, out);
            capture_names(rhs, out);
        }
        ExprKind::Assign { target, value, .. } => {
            capture_names(target, out);
            capture_names(value, out);
        }
        ExprKind::Range { start, end, .. } => {
            if let Some(x) = start {
                capture_names(x, out);
            }
            if let Some(x) = end {
                capture_names(x, out);
            }
        }
        ExprKind::Field { obj, .. } => capture_names(obj, out),
        ExprKind::Index { obj, index } => {
            capture_names(obj, out);
            capture_names(index, out);
        }
        ExprKind::Call { callee, args } => {
            capture_names(callee, out);
            for a in args {
                capture_names(a, out);
            }
        }
        ExprKind::MethodCall { recv, args, .. } => {
            capture_names(recv, out);
            for a in args {
                capture_names(a, out);
            }
        }
        ExprKind::StructLit { fields, .. } => {
            for f in fields {
                capture_names(&f.value, out);
            }
        }
        ExprKind::Array(xs) => {
            for x in xs {
                capture_names(x, out);
            }
        }
        ExprKind::Block(b) => capture_block(b, out),
        ExprKind::If { cond, then, else_ } => {
            capture_names(cond, out);
            capture_block(then, out);
            if let Some(x) = else_ {
                capture_names(x, out);
            }
        }
        ExprKind::Match { scrutinee, arms } => {
            capture_names(scrutinee, out);
            for a in arms {
                if let Some(g) = &a.guard {
                    capture_names(g, out);
                }
                capture_names(&a.body, out);
            }
        }
        ExprKind::While { cond, body } => {
            capture_names(cond, out);
            capture_block(body, out);
        }
        ExprKind::Loop { body } => capture_block(body, out),
        ExprKind::For { iter, body, .. } => {
            capture_names(iter, out);
            capture_block(body, out);
        }
        ExprKind::Return(x) | ExprKind::Break(x) => {
            if let Some(x) = x {
                capture_names(x, out);
            }
        }
        ExprKind::Dict(kv) => {
            for (k, v) in kv {
                capture_names(k, out);
                capture_names(v, out);
            }
        }
        // 嵌套匿名函数：内层体里用到的外层名字也要由外层闭包捕获（自由名字取并集，
        // 内层在创建时再从外层已捕获的槽里快照一份）。
        ExprKind::Closure { body, .. } => capture_names(body, out),
        ExprKind::Try(x) => capture_names(x, out),
        ExprKind::Cast { expr, .. } => capture_names(expr, out),
        ExprKind::Has { expr, .. } => capture_names(expr, out),
    }
}

fn capture_block(b: &Block, out: &mut std::collections::BTreeSet<String>) {
    for s in &b.stmts {
        match s {
            Stmt::Let(l) => capture_names(&l.value, out),
            Stmt::Value { expr, .. } => capture_names(expr, out),
        }
    }
}

pub fn compile_graph(graph: &ModuleGraph) -> Result<Unit, CompileError> {
    compile_graph_with(graph, &[], &[])
} /// Program-wide compile with a host function table (see [`compile_program_with`]).
pub fn compile_graph_with(
    graph: &ModuleGraph,
    host_sigs: &[HostSig],
    type_methods: &[(&'static str, &'static str)],
) -> Result<Unit, CompileError> {
    compile_graph_with_externals(graph, host_sigs, type_methods, &[], &[], &NO_HANDLE_CTORS)
}

/// 带"宿主导出的类型"的版本：`externals` 是 `(脚本全名, 字段表)`，
/// 补进类型表之后脚本侧 `P { x: 1 }` 能直接构造，不需要再声明一份 `struct`。
///
/// `handles` 是宿主句柄类型名：只补零字段的类型号，让 `as Chunk` 有东西可判。
/// 它们**不**进 `externals`，因为那个通道的语义是"可构造的字段布局"。
pub fn compile_graph_with_externals(
    graph: &ModuleGraph,
    host_sigs: &[HostSig],
    type_methods: &[(&'static str, &'static str)],
    externals: &[(String, Vec<rua_analysis::FieldInfo>)],
    handles: &[String],
    handle_ctors: &HashMap<String, rua_analysis::HandleCtor>,
) -> Result<Unit, CompileError> {
    let hosts: Vec<&'static str> = host_sigs
        .iter()
        .map(|h| &*Box::leak(h.name.clone().into_boxed_str()))
        .collect();
    struct Job<'a> {
        qualified: String,
        /// 模块内原名：`f` 或 `Type::method`（`by_module` 的键，模块逻辑名点分隔）。
        local: String,
        decl: &'a FnDecl,
        has_self: bool,
        module: &'a LoadedModule,
    }

    // 1. 全程序收集，先定下标
    let mut jobs: Vec<Job> = Vec::new();
    for m in &graph.modules {
        // 全名用 `::` 连（`a::b::f`），与源码写法一致；模块逻辑名本身是点分隔的
        let q = m.logical.replace('.', "::");
        for item in &m.module.items {
            match item {
                rua_syntax::ast::Item::Fn(f) if f.body.is_some() => jobs.push(Job {
                    qualified: format!("{q}::{}", f.name),
                    local: f.name.clone(),
                    decl: f,
                    has_self: false,
                    module: m,
                }),
                rua_syntax::ast::Item::Impl(i) => {
                    for f in &i.fns {
                        if f.body.is_some() {
                            jobs.push(Job {
                                qualified: format!("{q}::{}::{}", i.target, f.name),
                                local: format!("{}::{}", i.target, f.name),
                                decl: f,
                                has_self: f.params.first().is_some_and(|p| p.name == "self"),
                                module: m,
                            });
                        }
                    }
                }
                _ => {}
            }
        }
    }

    let mut by_module_map: HashMap<(String, String), usize> = HashMap::new();
    for (idx, job) in jobs.iter().enumerate() {
        by_module_map.insert((job.module.logical.clone(), job.local.clone()), idx);
    }
    // Arc 共享给每个 job 的 FnIndex：只增计数，不复制表。
    let by_module = Arc::new(by_module_map);
    // 按模块分组：原来在每个 job 的编译循环里全表扫 `by_module` 取本模块条目，
    // N 个 job × N 条 = O(N²)。这里分组一次，循环内按模块名直取。
    // 表本身用 `Arc` 共享：多数 job 不往可见集里插外部名，直接读基底即可；
    // 只有祖先链 / import 引入名字时才 `make_mut` 写时复制。
    let mut local_map: HashMap<String, HashMap<String, usize>> = HashMap::new();
    let mut methods_map: HashMap<String, HashMap<String, usize>> = HashMap::new();
    for (idx, job) in jobs.iter().enumerate() {
        local_map
            .entry(job.module.logical.clone())
            .or_default()
            .insert(job.local.clone(), idx);
        if job.local.contains("::") {
            methods_map
                .entry(job.module.logical.clone())
                .or_default()
                .insert(job.local.clone(), idx);
        }
    }
    let local_by_module: HashMap<String, Arc<HashMap<String, usize>>> =
        local_map.into_iter().map(|(k, v)| (k, Arc::new(v))).collect();
    let methods_by_module: HashMap<String, Arc<HashMap<String, usize>>> =
        methods_map.into_iter().map(|(k, v)| (k, Arc::new(v))).collect();

    // 2. 类型描述表：方法表要函数下标，所以必须排在函数表之后
    let mods: Vec<(&str, &rua_analysis::Symbols)> = graph
        .modules
        .iter()
        .map(|m| (m.logical.as_str(), &m.symbols))
        .collect();
    let (mut types, mut names) = crate::types::build(&mods, &by_module)?;
    types.add_externals(externals, &mut names);
    // 句柄：零字段、不可构造，只为了给 `as` 发一个编号。排在 `externals` 之后，
    // 脚本/宿主的真 struct 同名时它那一份优先（`add_handles` 见名跳过）。
    types.add_handles(handles, &mut names);

    // 内建方法名先登记：`array` / `dict` 没有 impl，`xs.push(..)` 的方法名
    // 不会出现在任何 impl 里，等编译到那一句再查就晚了（符号表是只读的）。
    intern_builtin_methods(&mut names);
    // 宿主方法名同理：`#[rua::impls]` 的方法没有脚本 `impl` 声明，
    // 名字也得在这里进符号表，否则静态调用点连 `CallMethodDyn` 都发不出去。
    for (_, m) in type_methods {
        names.intern(m);
    }

    // 3. 每个模块编译时只看"它自己 + 它 use 进来的"
    let escaped = scan_value_paths(
        jobs.iter()
            .map(|j| (j.qualified.as_str(), j.decl, j.has_self)),
    );
    let mut functions = Vec::with_capacity(jobs.len());
    // 匿名函数要排在所有具名函数之后（函数下标即数组下标），所以先攒着
    let mut lambda_buffer: Vec<Function> = Vec::new();
    for job in &jobs {
        let mut visible: Arc<HashMap<String, usize>> = local_by_module
            .get(&job.module.logical)
            .cloned()
            .unwrap_or_default();
        // 祖先链：子模块裸名就能调父模块（及祖先）的函数，私有也算 ——
        // "无 `pub` = 当前模块 + 后代可见"（ADR-078）。本模块自己的名字优先。
        let mut up = job.module.parent;
        while let Some(pi) = up {
            let ancestor = &graph.modules[pi];
            for name in ancestor.symbols.functions.keys() {
                if let Some(&idx) = by_module.get(&(ancestor.logical.clone(), name.clone())) {
                    Arc::make_mut(&mut visible).entry(name.clone()).or_insert(idx);
                }
            }
            up = ancestor.parent;
        }
        for imp in &job.module.symbols.imports {
            if imp.binds_module {
                continue; // `use a;` binds only the module name; its bare names stay invisible
            }
            // 逻辑名的段分隔是 `.`，`Import.module` 是按 `::` 切出来的段
            let from = imp.module.join(".");
            for (local, orig) in &imp.names {
                if let Some(&idx) = by_module.get(&(from.clone(), orig.clone())) {
                    if imp.glob {
                        // `use super::*;` 只填空：本模块自己的名字与祖先链优先
                        Arc::make_mut(&mut visible).entry(local.clone()).or_insert(idx);
                    } else {
                        Arc::make_mut(&mut visible).insert(local.clone(), idx);
                    }
                }
            }
        }

        // `use std::math;` 绑定的是最后一段，调用点写 `math::sqrt`；
        // 而 by_module 的键是逻辑名 `std.math`。这张表把两者接上。
        let mut aliases: HashMap<String, String> = HashMap::new();
        for imp in &job.module.symbols.imports {
            if imp.binds_module
                && let Some(last) = imp.module.last()
            {
                if imp.glob {
                    aliases
                        .entry(last.clone())
                        .or_insert_with(|| imp.module.join("."));
                } else {
                    aliases.insert(last.clone(), imp.module.join("."));
                }
            }
        }

        let methods: Arc<HashMap<String, usize>> = methods_by_module
            .get(&job.module.logical)
            .cloned()
            .unwrap_or_default();

        let index = FnIndex {
            visible,
            by_module: Arc::clone(&by_module),
            methods,
            aliases,
            module: job.module.logical.clone(),
        };
        // 带 `self` 的方法一律保留入口检查：方法表是运行期按 descriptor 查的
        // （`dyn` / 类型未知的接收者），静态调用点不覆盖全部可达路径。
        // 关联函数（`P::new`）没有接收者，动态分派调不到它（`CallMethodDyn`
        // 只认带 self 的方法），所以和普通函数同一套规则。
        let entry_checks = job.has_self || escaped.iter().any(|e| e == &job.decl.name);
        let (mut f, mut lambdas, fixups) = compile_fn(
            &job.qualified,
            job.decl,
            job.has_self,
            entry_checks,
            &index,
            &job.module.types,
            &types,
            &names,
            &job.module.symbols,
            &job.module.symbols.aliases,
            host_sigs,
            type_methods,
            handle_ctors,
        )?;
        // 回填匿名函数的真实下标：具名函数占 `0..jobs.len()`，其余按出现顺序排在后面
        let base = jobs.len() + lambda_buffer.len();
        for (cidx, k) in fixups {
            f.consts
                .set(cidx, rua_bytecode::Const::Func((base + k) as u32));
        }
        patch_nested_lambdas(&mut lambdas, base);
        lambda_buffer.extend(lambdas.into_iter().map(|l| l.func));
        functions.push(Arc::new(f));
    }

    for l in lambda_buffer {
        functions.push(Arc::new(l));
    }

    Ok(Unit {
        name: graph.entry.clone(),
        functions,
        symbols: names.into_vec(),
        types: types.descs,
        hosts,
    })
}

/// 回填嵌套匿名函数里的函数下标。
///
/// `lambdas` 里每个匿名函数自己的常量池也可能含 `Const::Func(u32::MAX)`
/// （它在体内又建了闭包）。`fixups` 里的目标序号都是**本函数匿名函数列表**
/// 内的局部下标，`base` 是这个列表在全局函数表里的起点。
fn patch_nested_lambdas(lambdas: &mut [LambdaFn], base: usize) {
    for lam in lambdas.iter_mut() {
        for &(cidx, k) in &lam.fixups {
            lam.func
                .consts
                .set(cidx, rua_bytecode::Const::Func((base + k) as u32));
        }
    }
}

/// 一个匿名函数及其内部嵌套匿名函数的回填表。
struct LambdaFn {
    func: Function,
    /// `(本函数 consts 下标, 目标匿名函数在本函数列表里的下标)`。
    fixups: Vec<(u32, usize)>,
}

#[allow(clippy::too_many_arguments)] // the compile context is a set of read-only refs; a struct would only move them around
fn compile_fn<'a>(
    name: &str,
    decl: &FnDecl,
    has_self: bool,
    entry_checks: bool,
    index: &'a FnIndex,
    types_table: &'a TypeTable,
    types: &'a crate::types::Types,
    names: &'a crate::types::Names,
    symbols: &'a rua_analysis::Symbols,
    aliases: &'a HashMap<String, rua_analysis::TypeAliasInfo>,
    host_sigs: &'a [HostSig],
    type_methods: &'a [(&'static str, &'static str)],
    handle_ctors: &'a HashMap<String, rua_analysis::HandleCtor>,
) -> Result<(Function, Vec<LambdaFn>, Vec<(u32, usize)>), CompileError> {
    let mut c = FnCompiler::new(
        index,
        types,
        names,
        symbols,
        aliases,
        host_sigs,
        type_methods,
        handle_ctors,
    );
    c.fn_name = name.to_string();
    c.entry_checks = entry_checks;
    c.types_table = Some(types_table);
    // `?` 只管可空（`T?` / `any?`）：它是"没有值就提前退出"，`Result` 是普通
    // 类型，不参与（ADR-029）。没写返回类型就不限制 —— 半强类型的约定是"标了才管"。
    c.ret_try_ok = decl.ret.as_ref().is_none_or(|t| t.nullable);
    let rt = c.resolve_opt(&decl.ret);
    c.ret_ty = rt;
    c.in_async = decl.is_async;
    c.scope();
    // `self` 占槽 0：方法调用的接收者就是这个位置（与 `Call` 窗口 arg0 对齐）
    if has_self {
        let slot = c.alloc()?;
        c.bind("self".to_string(), slot);
        // `impl P { fn f(self) }` 的 `self` 是 `P` —— 名字来自函数全名的前半段。
        c.self_ty = name.rsplit_once("::").map(|(owner, _)| owner.to_string());
        c.slot_types.push((
            slot,
            "self".to_string(),
            TyRef::new(rua_analysis::Ty::Object),
        ));
    }
    // 参数占 `0..argc` —— 这是调用约定的一半（另一半在 `Call` 的窗口上）。
    // `self` 就是第 0 个参数，没有特殊槽位，只是绑定名固定。
    for (i, p) in decl.params.iter().enumerate() {
        if has_self && i == 0 {
            continue; // already bound above
        }
        let slot = c.alloc()?;
        if slot as usize != i {
            return Err(CompileError::new("parameter slots are not allocated contiguously from 0"));
        }
        c.bind(p.name.clone(), slot);
        let st = c.resolve_opt(&p.ty);
        // 入口检查（ADR-004 §6.4）：一个被调方入口覆盖所有调用点，比在
        // 每个调用点各查一次省代码。`T?` 与未标注跳过 —— 它们本来就不承诺。
        //
        // 这条指令同时是 `type_meta.checked_at` 的落点：JIT 从它之后可以
        // 无条件信任这个槽（ADR-004 §11.1 的"第 2 级真值"）。
        if c.entry_checks
            && !st.ty.is_dynamic()
            && !st.nullable
            && st.ty != rua_analysis::Ty::None
            // 同 `emit_check`：`Result<T, E>` 是纯静态事实（运行期只有 `$tag`），
            // `type_id()` 落到 0。发这条 `CheckType` 等于拿 `#0` 去比，任何实参都
            // 通不过 —— `fn f(r: Result<int, string>)` 一调就炸。
            && !matches!(st.ty, rua_analysis::Ty::ResultOf(..))
        {
            let ip = c.code.len() as u32;
            c.emit(
                Instr::new(Op::CheckType, slot, 0, 0, st.ty.type_id()),
                p.span,
            );
            c.checked.push((slot, ip));
        }
        c.slot_types.push((slot, p.name.clone(), st));
    }

    let body = decl.body.as_ref().expect("the caller filters out body-less functions");
    let tail = c.block_tail_ty(body);
    let mut ret = c.alloc()?;
    c.block_value(body, ret, true)?;
    let want = c.ret_ty.clone();
    c.coerce_numeric(ret, tail.as_ref(), &want, decl.span)?;
    // `block_tail_ty` 只给得出 `expr_tys` 里的类型；尾表达式是算术时它什么
    // 都不说，于是每个带 `-> T` 的函数都要在返回前多一条 `CheckType` ——
    // 方法调用密集的基准上这就是十几个百分点。这里再问一次 `proven_ty`。
    let vty = tail.or_else(|| c.block_tail_proven(body));
    c.emit_check(ret, &want, vty, decl.span);
    if c.in_async {
        let h = c.alloc()?;
        c.emit(Instr::new(Op::MakeFuture, h, ret, 0, 0), decl.span);
        ret = h;
    }
    c.emit(Instr::unary(Op::Return, ret, 0), decl.span);

    let mut type_meta = Vec::new();
    // 类型表按**声明名**索引（自由函数是 `hot`，方法是 `P::double`），而 unit 里
    // 的函数名带模块前缀（`ann::hot`）。两套口径对不上，这张表就一直恒为空 ——
    // 于是"编译器知道每个槽是什么类型"只是纸面事实，没有任何优化能消费它。
    // 先精确匹配，不行再剥掉一层模块前缀。
    let ftypes = types_table.function(name).or_else(|| {
        let (_, rest) = name.split_once("::")?;
        types_table.function(rest)
    });
    if let Some(types) = ftypes {
        for (slot, var, ty) in &c.slot_types {
            let resolved = if ty.is_dynamic() {
                types
                    .locals
                    .iter()
                    .chain(types.params.iter())
                    .find(|l| &l.name == var)
                    .map(|l| l.ty.clone())
                    .unwrap_or_else(|| ty.clone())
            } else {
                ty.clone()
            };
            if resolved.ty.is_dynamic() {
                // `is_dynamic()` 把 `Ty::Named` 也算"不确定"（§3.1：具名类型的
                // 一致性检查要查符号表，`Ty` 这层不敢下判断）。但对 codegen 来说
                // "这是个 `P`" 是**确定的事实** —— 静态字段偏移全靠它。这里把
                // 名字解析成 descriptor 的 `type_id`，解析不出来才真的跳过。
                let rua_analysis::Ty::Named(n) = &resolved.ty else {
                    continue;
                };
                let Some(ti) = c.types.by_name(n) else {
                    continue;
                };
                type_meta.push(SlotType {
                    slot: *slot as u16,
                    type_id: c.types.descs[ti].type_id.0,
                    nullable: resolved.nullable,
                    checked_at: c
                        .checked
                        .iter()
                        .find(|(s, _)| s == slot)
                        .map_or(0, |(_, ip)| ip + 1),
                });
                continue;
            }
            type_meta.push(SlotType {
                slot: *slot as u16,
                type_id: resolved.ty.type_id(),
                nullable: resolved.nullable,
                // `ip + 1`：0 保留给"未插检查（静态可证）"。入口检查常常
                // 正好落在 ip 0，直接用 ip 会把它误读成"没查过"。
                checked_at: c
                    .checked
                    .iter()
                    .find(|(s, _)| s == slot)
                    .map_or(0, |(_, ip)| ip + 1),
            });
        }
    }

    Ok((
        {
            // 挂起点描述符在**这里**就算好（ADR-067 §11）：`await` 位置静态、
            // 槽号静态，活跃集合是反向数据流的定值。算完就是编译产物的一部分。
            let mut f = Function {
                name: name.to_string(),
                params: decl.params.len() as u8,
                frame_slots: c.high_water,
                code: c.code,
                consts: c.consts,
                lines: c.lines,
                type_meta,
                profile: Vec::new(),
                is_async: decl.is_async,
                suspend: Vec::new(),
            };
            f.suspend = rua_bytecode::liveness::suspend_points(&f);
            f
        },
        c.lambdas,
        c.lambda_fixups,
    ))
}

struct LoopCtx {
    breaks: Vec<usize>,
    continues: Vec<usize>,
}

struct FnCompiler<'a> {
    index: &'a FnIndex,
    types: &'a crate::types::Types,
    names: &'a crate::types::Names,
    /// 本模块的符号表。只用于查**单段名**调用的参数类型 ——
    /// 隐式 `int → float` 要知道形参是不是 `float`（ADR-015）。
    symbols: &'a rua_analysis::Symbols,
    /// 类型别名表（ADR-014）。标注里的别名必须在这里展开，否则 `as Cells`
    /// 会拿到 0 号 type_id（别名不在 `Unit.types` 里）。
    aliases: &'a HashMap<String, rua_analysis::TypeAliasInfo>,
    /// 本函数在类型标注表里的名字（`模块::fn` / `Type::method`），用来查推导类型
    fn_name: String,
    /// 本函数里 `self` 的类型名（`impl P` 的 `P`）。见 `proven_ty`。
    ///
    /// 单独存一份而不是从 `fn_name` 里切：闭包的 `fn_name` 是
    /// `P::double::__lambda_0`，切出来的东西不是类型名。
    self_ty: Option<String>,
    types_table: Option<&'a TypeTable>,
    code: Vec<Instr>,
    consts: ConstantPool,
    lines: Vec<LineEntry>,
    /// 下一个可用槽号；临时值用 `free_to` 回退复用。
    next: u8,
    high_water: u16,
    scopes: Vec<HashMap<String, u8>>,
    loops: Vec<LoopCtx>,
    /// 槽号 → 变量名 + 标注类型（生成 `SlotType` 用）
    slot_types: Vec<(u8, String, TyRef)>,
    /// 槽号 → 推导类型，只记**表达式结果**里能确定的那些（变量、struct 字面量）。
    /// 方法分派查这张表；`free_to` 会清掉失效的槽，避免槽复用后误判。
    expr_tys: HashMap<u8, rua_analysis::Ty>,
    /// 当前位置的表达式值没人要（语句带分号）。只用来省掉赋值表达式末尾
    /// 那条纯装饰的 `LoadNone` —— 循环里每轮能省两条。
    discard: bool,
    /// 本函数是否允许 `?`（返回 `Result` / `Option` / 可空标注时才允许）。
    ret_try_ok: bool,
    /// 本函数的返回类型（已展开别名）。`Return` 靠它做隐式 `int → float`。
    ret_ty: TyRef,
    /// 当前函数是不是 `async fn`（ADR-067）：每个返回出口都要先包成 Future。
    in_async: bool,
    /// 宿主函数表（名字 + 参数个数）。编译期只做名字解析和参数个数检查，
    /// 实现挂在 `Vm` 上 —— 后端不需要知道宿主那边长什么样。
    hosts: &'a [HostSig],
    /// 宿主挂在具名类型上的方法 `(类型, 方法名)`（`#[rua::impls]`）。
    ///
    /// 这些方法不在脚本的 `impl` 里，descriptor 的 `methods` 看不到，所以
    /// 静态调用点找不到时不能当错误 —— 要退到 `CallMethodDyn` 让运行期查。
    type_methods: &'a [(&'static str, &'static str)],
    /// 本函数里出现的匿名函数编译结果（ADR-008）。由 `compile_fn` 收集，
    /// 统一 append 到函数表尾部。
    lambdas: Vec<LambdaFn>,
    /// 占位常量回填表：`(consts 下标, 该 lambda 的全局序号)`。
    lambda_fixups: Vec<(u32, usize)>,
    /// 本函数里哪些槽是**匿名函数捕获进来的**（ADR-082）。
    ///
    /// 只用于一件事：拦住对捕获变量的赋值。捕获是按值快照，赋值只改闭包自己
    /// 那份 —— 静默地"什么都没发生"是最难查的一类错，宁可编译期拒。
    capture_slots: std::collections::HashSet<u8>,
    /// 槽号 → 插入 `CheckType` 的 ip。生成 `type_meta.checked_at` 用
    /// （ADR-004 §11.3）：JIT 从这条指令之后可以无条件信任该槽的标注。
    checked: Vec<(u8, u32)>,
    /// 是否给参数插入口检查（ADR-041）。只有"函数值逃逸出去"的函数才需要：
    /// 纯静态调用的函数，每个调用点的实参类型编译期已经查过（ADR-032），
    /// 入口再查一遍等于给每次调用白加一条指令。
    entry_checks: bool,
    /// 句柄构造器表：`Counter { n: 5 }` 编成一次宿主工厂调用。
    ///
    /// 空表 = 所有句柄都构造不了（`Counter { … }` 报"不是 struct"）。
    handle_ctors: &'a HashMap<String, rua_analysis::HandleCtor>,
}

impl<'a> FnCompiler<'a> {
    fn new(
        index: &'a FnIndex,
        types: &'a crate::types::Types,
        names: &'a crate::types::Names,
        symbols: &'a rua_analysis::Symbols,
        aliases: &'a HashMap<String, rua_analysis::TypeAliasInfo>,
        hosts: &'a [HostSig],
        type_methods: &'a [(&'static str, &'static str)],
        handle_ctors: &'a HashMap<String, rua_analysis::HandleCtor>,
    ) -> Self {
        Self {
            index,
            types,
            names,
            symbols,
            aliases,
            hosts,
            type_methods,
            handle_ctors,
            fn_name: String::new(),
            self_ty: None,
            types_table: None,
            code: Vec::new(),
            consts: ConstantPool::new(),
            lines: Vec::new(),
            next: 0,
            high_water: 0,
            scopes: Vec::new(),
            loops: Vec::new(),
            slot_types: Vec::new(),
            expr_tys: HashMap::new(),
            discard: false,
            ret_ty: TyRef::new(rua_analysis::Ty::Dynamic),
            in_async: false,
            ret_try_ok: false,
            lambdas: Vec::new(),
            lambda_fixups: Vec::new(),
            capture_slots: Default::default(),
            checked: Vec::new(),
            entry_checks: false,
        }
    }

    /// 展开别名后解析一个标注类型（ADR-014）。
    fn resolve_opt(&self, r: &Option<rua_syntax::ast::TypeRef>) -> TyRef {
        match r {
            Some(t) => TyRef::resolve(t, self.aliases),
            None => TyRef::new(rua_analysis::Ty::Dynamic),
        }
    }

    /// 块尾表达式的静态类型（没有块尾值就是 `None`）。
    ///
    /// 隐式返回要用它做 `int → float` 提升：`fn f() -> float { 1 }` 末尾那个
    /// `1` 走的是 `block_value`，不经过 `Stmt::Return`。
    fn block_tail_ty(&self, b: &Block) -> Option<rua_analysis::Ty> {
        match b.stmts.last()? {
            Stmt::Value { expr, semi } if !*semi => self.static_ty_of(expr),
            _ => None,
        }
    }

    /// 隐式 `int → float` 的运行期落地（ADR-015）。
    ///
    /// 静态检查允许把 `int` 传给 `float`（算术提升的一部分），但 `Value` 的
    /// tag 不会自己变 —— 不插这条 `ToFloat`，`let x: float = 1;` 打印出来是
    /// `1` 而不是 `1.0`，按 float 走的后续代码也拿不到 float。
    ///
    /// 只在**求值前**能确定源类型时插（`static_ty_of` 的规则，见 ADR-009）。
    /// 源类型未知就不插：半强类型的约定是"标了才管"，不能凭空多一条指令。
    fn coerce_numeric(
        &mut self,
        slot: u8,
        from: Option<&rua_analysis::Ty>,
        want: &TyRef,
        span: Span,
    ) -> Result<u8, CompileError> {
        if want.nullable || want.ty != rua_analysis::Ty::Float {
            return Ok(slot);
        }
        match from {
            Some(rua_analysis::Ty::Int) | Some(rua_analysis::Ty::Number) => {
                // **原地**转换：`ToFloat s, s`。调用窗口要求实参落在
                // `dst+1, dst+2, ...`，新分配一个槽会让 `debug_assert_eq!(v, next-1)` 失败。
                self.emit(Instr::three(Op::ToFloat, slot, slot, 0), span);
                self.expr_tys.insert(slot, rua_analysis::Ty::Float);
                Ok(slot)
            }
            _ => Ok(slot),
        }
    }

    /// 收尾：把编译结果打包成 `Function`。匿名函数用它；主函数在 `compile_fn`
    /// 末尾还要生成 `type_meta`，所以不走这里。
    fn finish(&mut self, name: &str, params: u8) -> Function {
        let mut f = Function {
            name: name.to_string(),
            params,
            frame_slots: self.high_water,
            code: std::mem::take(&mut self.code),
            consts: std::mem::take(&mut self.consts),
            lines: std::mem::take(&mut self.lines),
            type_meta: Vec::new(),
            profile: Vec::new(),
            // 匿名函数没有 `async` 写法，但可能被写在 `async fn` 里：
            // 跟着外层的标志走，别让"码里有 `Await` 却不是 async"这种自相矛盾
            // 的形状进镜像（解码那边会拒）。
            is_async: self.in_async,
            suspend: Vec::new(),
        };
        // 同上：描述符是编译产物，不放给运行期再算。
        f.suspend = rua_bytecode::liveness::suspend_points(&f);
        f
    }

    /// 表达式**静态**能确定的类型（不求值）。只认两种：单段变量名、struct 字面量。
    ///
    /// 为什么要专门写一个：`print(p.fmt())` 这类实参的类型要**求值前**判断，
    /// 求值后再看槽类型，拿到的是"方法返回值"的类型，会把字符串误当对象。
    fn static_ty_of(&self, e: &Expr) -> Option<rua_analysis::Ty> {
        match &e.kind {
            // 字面量：求值前后类型不会变，可以安全地当静态类型用
            ExprKind::Int(_) => Some(rua_analysis::Ty::Int),
            ExprKind::Float(_) => Some(rua_analysis::Ty::Float),
            // 字符串/布尔/None 也要认出类型，否则 `"abc".nope()` 掉进"方法名
            // 不在符号表里"这条内部文案，而不是"`string` 没有方法 `nope`"
            ExprKind::Str(_) | ExprKind::Interp(_) => Some(rua_analysis::Ty::Str),
            ExprKind::Lit(Lit::Bool(_)) => Some(rua_analysis::Ty::Bool),
            ExprKind::Lit(Lit::None) => Some(rua_analysis::Ty::None),
            ExprKind::Path(p) if p.segments.len() == 1 => {
                let slot = self.lookup(p.last())?;
                self.slot_ty(slot)
            }
            ExprKind::StructLit { path, .. } => {
                Some(rua_analysis::Ty::Named(path.segments.join("::")))
            }
            _ => None,
        }
    }

    /// 这个表达式如果有 `fmt` 方法（`impl Display for T` / `impl T { fn fmt }`），
    /// 返回它的函数下标。`print` 靠它决定要不要先调 `fmt`（ADR-009）。
    fn fmt_of_expr(&self, e: &Expr) -> Option<u32> {
        // `Ok(1)` / `Msg::Move(..)`：构造点是静态的，类型当场就知道 ——
        // `static_ty_of` 只认字面量与路径（求值前后不会变），构造表达式
        // 得在这里补一刀，否则 `print(Ok(1))` 永远走默认渲染。
        let name = match &e.kind {
            ExprKind::Call { callee, .. } => {
                let ExprKind::Path(p) = &callee.kind else {
                    return None;
                };
                let ti = if let Some((en, v)) = split_variant(&p.segments) {
                    self.types.enum_variant_of(&en, v)?.0
                } else if p.segments.len() == 1 {
                    if let Some((ti, _, _)) = self.types.result_variant(p.segments[0].as_str()) {
                        ti
                    } else {
                        // 普通函数调用：返回类型标注是具名类型（`-> Result`）才继续
                        let sig = self.symbols.function(p.last())?;
                        let ret = sig.ret.as_ref()?;
                        let rua_analysis::Ty::Named(n) =
                            rua_analysis::types::TyRef::resolve(ret, self.aliases).ty
                        else {
                            return None;
                        };
                        self.types
                            .by_name(&n)
                            .or_else(|| self.types.by_name(n.rsplit("::").next().unwrap_or(&n)))?
                    }
                } else {
                    return None;
                };
                self.names.name_of(self.types.descs[ti].name)?.to_string()
            }
            _ => {
                let rua_analysis::Ty::Named(name) = self.static_ty_of(e)? else {
                    return None;
                };
                name
            }
        };
        let short = name.rsplit("::").next().unwrap_or(&name).to_string();
        let ti = self
            .types
            .by_name(&name)
            .or_else(|| self.types.by_name(&short))?;
        let desc = self.types.descs[ti];
        desc.methods
            .iter()
            .find(|m| m.has_self && self.names.name_of(m.name) == Some("fmt"))
            .map(|m| m.func.0)
    }

    /// 只有**写在源码里的标注**算契约。`var_tyref` 会退到类型表里的推导
    /// 结果，那条不能当契约用 —— 未标注变量在 ADR-030 下是可以换类型的
    /// （`let x = "s"; x = 41`），拿推导类型去查会把脚本式写法全判死。
    fn annotation_of(&self, var: &str) -> Option<rua_analysis::TyRef> {
        let (_, _, t) = self.slot_types.iter().find(|(_, n, _)| n == var)?;
        if t.is_dynamic() {
            None
        } else {
            Some(t.clone())
        }
    }

    /// `CheckNotNone`（ADR-005 §3.1）：一个**可空**的值被当成非空用
    /// （取字段、调方法）时，先在这儿把 `None` 拦住。
    ///
    /// 为什么不能省：`let p: Player? = find(); p.name` 现在的报错来自
    /// `GetFieldDyn` 内部（"字段不存在"），说的是实现细节，不是"你手上这个
    /// 值可能是 None"。这条指令只在**静态类型带 `?`** 的接收者前面发，
    /// 普通代码一条都不多发。
    fn check_not_none(&mut self, slot: u8, recv: &Expr, sp: Span) {
        let ExprKind::Path(p) = &recv.kind else {
            return;
        };
        if p.segments.len() != 1 {
            return;
        }
        if self.var_tyref(p.last()).is_some_and(|t| t.nullable) {
            self.emit(Instr::unary(Op::CheckNotNone, slot, 0), sp);
        }
    }

    /// 标注的运行时兜底（ADR-004 §6.4）：静态能证就省掉这条指令，证不了
    /// 就让它在运行时炸，而不是让一个假承诺一路骗到字段访问。
    ///
    /// `value_ty` 是**值**的静态类型（不是槽的标注）：`Int` 装进 `int` 是
    /// 静态可证，插指令纯属浪费；`Dynamic`（来自 FFI / 未标注函数 / `any`）
    /// 才真需要查。
    fn emit_check(&mut self, slot: u8, want: &TyRef, value_ty: Option<rua_analysis::Ty>, sp: Span) {
        if want.is_dynamic() || want.nullable || want.ty == rua_analysis::Ty::None {
            return;
        }
        // `Result<T>` 载荷是纯静态事实：运行期只有 `$tag`，查不出内层是什么，
        // 发一条 `CheckType` 只会拿 `type_id()=0` 去比 —— 白费一次检查。
        if matches!(want.ty, rua_analysis::Ty::ResultOf(..)) {
            return;
        }
        if matches!(&value_ty, Some(t) if !t.is_dynamic() && t.compatible(&want.ty)) {
            return;
        }
        let ip = self.code.len() as u32;
        self.emit(Instr::new(Op::CheckType, slot, 0, 0, want.ty.type_id()), sp);
        self.checked.push((slot, ip));
    }

    /// 比 `static_ty_of` 多认一层算术：`a + b` 两侧都是 `int` 时结果就是
    /// `int`，不用为了一条 `CheckType` 把好端端的返回值检查留在热路径里。
    ///
    /// **只用来省检查，不用来定分派**：猜错的方向必须是"多插一条检查"，
    /// 不能是"少查一次"。所以 `Div` 一律按 `float` 报（`7/2` 到底是 3 还是
    /// 3.5 这里不去猜），猜错了顶多是把检查留下来。
    fn proven_ty(&self, e: &Expr) -> Option<rua_analysis::Ty> {
        if let Some(t) = self.static_ty_of(e) {
            return Some(t);
        }
        // 标注过的变量/参数：标注就是它的静态类型。这条让 `a + b`（两个
        // `int` 参数）不必在返回前再查一次。
        // `self` 的类型不在标注里：声明它的是 impl 的 target（`impl P` → `P`）。
        // 以前这里现从 `fn_name`（`P::double`）里切，闭包一进来就切错了 ——
        // 闭包自己的 `fn_name` 是 `P::double::__lambda_0`，切出来的"类型"
        // 叫 `P::double`，字段一个都找不到。所以改成编译期钉住的 `self_ty`。
        if matches!(e.kind, ExprKind::SelfValue) {
            return self.self_ty.clone().map(rua_analysis::Ty::Named);
        }
        if let ExprKind::Path(p) = &e.kind {
            if p.segments.len() == 1 {
                if p.last() == "self" {
                    if let Some(owner) = self.self_ty.clone() {
                        return Some(rua_analysis::Ty::Named(owner));
                    }
                }
                if let Some(a) = self.annotation_of(p.last()) {
                    return Some(a.ty);
                }
            }
        }
        // 字段：`self.x` 的类型在 descriptor 里，是编译期事实（ADR-004 §11.1
        // 的第 1 级）。有了它 `self.x * 2` 就能静态定成 `int`。
        if let ExprKind::Field { obj, name, .. } = &e.kind {
            if let Some(rua_analysis::Ty::Named(tn)) = self.proven_ty(obj) {
                let short = tn.rsplit("::").next().unwrap_or(&tn).to_string();
                let ti = self
                    .types
                    .by_name(&tn)
                    .or_else(|| self.types.by_name(&short))?;
                let field = self.types.descs[ti]
                    .fields
                    .iter()
                    .find(|f| self.names.name_of(f.name) == Some(name.as_str()))?;
                return ty_of_kind(field.kind);
            }
            return None;
        }
        // 已知函数的调用：返回标注就是结果的静态类型
        if let ExprKind::Call { callee, .. } = &e.kind {
            if let ExprKind::Path(p) = &callee.kind {
                if let Some(sig) = self.symbols.function(p.last()) {
                    let r = self.resolve_opt(&sig.ret);
                    if !r.ty.is_dynamic() && !r.nullable {
                        return Some(r.ty);
                    }
                }
            }
            return None;
        }
        // 分支表达式：各分支的值类型一致时整体就是那个类型。`fib` 的
        // `if n < 2 { n } else { fib(n-1) + fib(n-2) }` 正靠这条省掉检查。
        if let ExprKind::If { then, else_, .. } = &e.kind {
            let a = self.block_tail_proven(then)?;
            let b = self.proven_ty(else_.as_ref()?)?;
            return (a == b).then_some(a);
        }
        if let ExprKind::Block(b) = &e.kind {
            return self.block_tail_proven(b);
        }
        let ExprKind::Binary { op, lhs, rhs } = &e.kind else {
            return None;
        };
        match op {
            BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
                Some(rua_analysis::Ty::Bool)
            }
            BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Rem => {
                let l = self.proven_ty(lhs)?;
                let r = self.proven_ty(rhs)?;
                if l == rua_analysis::Ty::Int && r == rua_analysis::Ty::Int {
                    Some(rua_analysis::Ty::Int)
                } else if l.is_numeric() && r.is_numeric() {
                    Some(rua_analysis::Ty::Float)
                } else {
                    None
                }
            }
            BinOp::Div => {
                let l = self.proven_ty(lhs)?;
                let r = self.proven_ty(rhs)?;
                if l.is_numeric() && r.is_numeric() {
                    Some(rua_analysis::Ty::Float)
                } else {
                    None
                }
            }
            // 位运算两边都是 int 时结果一定是 int（分析层已拦住别的类型），
            // 所以只有"都证明成 int"这一条能给静态结论。
            BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor | BinOp::Shl | BinOp::Shr => {
                let l = self.proven_ty(lhs)?;
                let r = self.proven_ty(rhs)?;
                if l == rua_analysis::Ty::Int && r == rua_analysis::Ty::Int {
                    Some(rua_analysis::Ty::Int)
                } else {
                    None
                }
            }
            BinOp::And | BinOp::Or => None,
        }
    }

    /// 块的值类型（顺着最后一条语句往回收 `return`）。
    fn block_tail_proven(&self, b: &Block) -> Option<rua_analysis::Ty> {
        match b.stmts.last()? {
            Stmt::Value { expr, .. } => match &expr.kind {
                ExprKind::Return(Some(inner)) => self.proven_ty(inner),
                ExprKind::Return(None) | ExprKind::Break(_) | ExprKind::Continue => None,
                _ => self.proven_ty(expr),
            },
            Stmt::Let(_) => None,
        }
    }

    /// 某槽里变量的**推导**类型（不是标注）。方法分派靠它做单态化。
    fn slot_ty(&self, slot: u8) -> Option<rua_analysis::Ty> {
        if let Some(t) = self.expr_tys.get(&slot) {
            return Some(t.clone());
        }
        let (_, var, _) = self.slot_types.iter().find(|(s, _, _)| *s == slot)?;
        self.var_ty(var)
    }

    fn var_ty(&self, var: &str) -> Option<rua_analysis::Ty> {
        self.var_tyref(var).map(|r| r.ty)
    }

    /// 同 `var_ty`，但保留 `?` 后缀（`TyRef.nullable`）。
    ///
    /// `?` 能不能省掉就看这个标志，而 `Ty` 里没有它。
    fn var_tyref(&self, var: &str) -> Option<rua_analysis::TyRef> {
        let (_, _, annotated) = self.slot_types.iter().find(|(_, n, _)| n == var)?;
        if !annotated.is_dynamic() {
            return Some(annotated.clone());
        }
        let t = self.types_table?;
        // 类型表里的键不带模块前缀（`main` / `Circle::area`），这里要对齐
        let local = self
            .fn_name
            .split_once("::")
            .map(|(_, rest)| rest)
            .unwrap_or(&self.fn_name);
        let f = t.function(&self.fn_name).or_else(|| t.function(local))?;
        f.locals
            .iter()
            .chain(f.params.iter())
            .find(|l| &l.name == var)
            .map(|l| l.ty.clone())
    }

    /// `?` 后面这个值静态上一定不是空吗？能证明就省掉 `TryPropagate`。
    ///
    /// 只认两种写法：单段变量、单段函数调用 —— 这两种能拿到**带 `?` 的**签名。
    /// 字段、下标、跨模块调用查不到，一律保守保留检查。
    /// `dict` 不省：它可能是 `Result`，`ok: false` 要上抛。
    fn try_is_trivial(&self, inner: &Expr) -> bool {
        let r = match &inner.kind {
            ExprKind::Path(p) if p.segments.len() == 1 => self.var_tyref(p.last()),
            ExprKind::Call { callee, .. } => match &callee.kind {
                ExprKind::Path(p) if p.segments.len() == 1 => self
                    .symbols
                    .function(p.last())
                    .and_then(|s| s.ret.as_ref())
                    .map(|t| rua_analysis::TyRef::resolve(t, self.aliases)),
                _ => None,
            },
            _ => None,
        };
        match r {
            Some(r) => {
                !r.nullable
                    && match &r.ty {
                        rua_analysis::Ty::Bool
                        | rua_analysis::Ty::Int
                        | rua_analysis::Ty::Float
                        | rua_analysis::Ty::Number
                        | rua_analysis::Ty::Str
                        | rua_analysis::Ty::Array
                        | rua_analysis::Ty::ArrayOf(_)
                        | rua_analysis::Ty::Object
                        | rua_analysis::Ty::Func(_)
                        | rua_analysis::Ty::Type => true,
                        // `Result` 也是具名类型，但它底层是 dict：`ok: false` 要上抛
                        rua_analysis::Ty::Named(n) => {
                            n.rsplit("::").next().unwrap_or(n) != "Result"
                        }
                        _ => false,
                    }
            }
            None => false,
        }
    }

    fn symbol(&self, name: &str) -> Result<rua_core::span::SymbolId, CompileError> {
        self.names.get(name).ok_or_else(|| {
            CompileError::new(format!("name `{name}` is missing from the symbol table (compiler bug)"))
        })
    }

    /// 字段名符号。
    ///
    /// 名字不在表里只有一种正常原因：这个类型没有这个字段（`p.a`，而 `Point`
    /// 只有 `x`）。报诊断而不是漏成内部错误 —— 静态类型未知时（`any`）也一样，
    /// 运行期 `GetFieldDyn` 会再兜一次。
    fn field_sym(
        &self,
        name: &str,
        ty: Option<&rua_analysis::Ty>,
    ) -> Result<rua_core::span::SymbolId, CompileError> {
        match self.names.get(name) {
            Some(s) => Ok(s),
            None => {
                // 名字印出来。以前只有 `Ty::Named` 印名字，内建类型统一落到
                // "the type"，于是 `int` 上没有的字段报成"the type 上没有"，
                // 读者看不出是哪个类型。`display()` 对 `Named` 已经是短名，
                // 只有动态（以及"压根不知道"）要说成 `any` —— 那是能写回源码
                // 的那个词，`display()` 给的 "dynamic" 抄不回去。
                let on = match ty {
                    Some(rua_analysis::Ty::Dynamic) | None => "any".to_string(),
                    Some(t) => t.display(),
                };
                Err(CompileError::new(format!("`{on}` has no field `{name}`")))
            }
        }
    }

    /// 静态布局：静态类型确定、能定位到 descriptor、且字段名在下标表里
    /// → `(类型下标, 字段下标)`。
    ///
    /// 返回 `None` 就走 `GetFieldDyn`。**这不是兜底，是权威路径**：`GetFieldDyn`
    /// 按名字查，永远是对的；静态下标只是它的快路。所以判不准就退回，判错才
    /// 是 bug —— `any` / 接口 / 宿主句柄（`#[rua::handle]`，没有 descriptor）
    /// 都天然落进 `None`。
    ///
    /// `#[rua::ty]` 的外部类型**会命中**：它们的 descriptor 与脚本 struct 按
    /// 同一套规则生成（字段 16 字节一格、顺序即声明序），所以 `Vec2` / `Color`
    /// 这类宿主类型在脚本里读字段也走快路。
    fn field_layout(&self, ty: Option<&rua_analysis::Ty>, name: &str) -> Option<(u32, u8)> {
        let Some(rua_analysis::Ty::Named(n)) = ty else {
            return None;
        };
        let ti = self.types.by_name(n)?;
        let desc = self.types.descs.get(ti)?;
        let sym = self.names.get(name)?;
        let idx = desc.fields.iter().position(|x| x.name == sym)?;
        Some((u32::try_from(ti).ok()?, u8::try_from(idx).ok()?))
    }

    /// 读一个字段到 `dst`：静态布局已知发 `LoadField`，否则 `GetFieldDyn`。
    ///
    /// `sid` 由调用方先经 `field_sym` / `symbol` 取到 —— 那里同时负责"这个
    /// 类型根本没有这个字段"的编译期报错，快路不该绕过它。
    fn read_field(
        &mut self,
        dst: u8,
        obj: u8,
        name: &str,
        ty: Option<&rua_analysis::Ty>,
        sid: rua_core::span::SymbolId,
        span: Span,
    ) {
        match self.field_layout(ty, name) {
            Some((ti, index)) => self.emit(Instr::new(Op::LoadField, dst, obj, index, ti), span),
            None => self.emit(Instr::new(Op::GetFieldDyn, dst, obj, 0, sid.0), span),
        }
    }

    /// 写一个字段：静态布局已知发 `StoreField`，否则 `SetFieldDyn`。
    ///
    /// 与 `read_field` 同一个判据、同一份 `field_layout`。写这一侧出错比读更贵：
    /// 下标错了不会崩，只会安静地改坏另一个字段，所以 VM 那边保留了
    /// descriptor 指针校验。
    fn write_field(
        &mut self,
        obj: u8,
        val: u8,
        name: &str,
        ty: Option<&rua_analysis::Ty>,
        sid: rua_core::span::SymbolId,
        span: Span,
    ) {
        match self.field_layout(ty, name) {
            Some((ti, index)) => self.emit(Instr::new(Op::StoreField, obj, val, index, ti), span),
            None => self.emit(Instr::new(Op::SetFieldDyn, obj, val, 0, sid.0), span),
        }
    }

    // ------------------------------------------------------------ 槽与作用域

    fn alloc(&mut self) -> Result<u8, CompileError> {
        if self.next == u8::MAX {
            return Err(CompileError::new(
                "register overflow: one function exceeds 255 slots (lifted once M3 adds slot reuse)",
            ));
        }
        let slot = self.next;
        self.next += 1;
        self.high_water = self.high_water.max(self.next as u16);
        Ok(slot)
    }

    /// 回退到 `mark`。只会被用来释放临时值 —— 变量的槽不复用。
    fn free_to(&mut self, mark: u8) {
        if mark < self.next {
            self.next = mark;
        }
        // 被释放的槽里那个值已经没人要了，类型标注也要一起丢
        self.expr_tys.retain(|slot, _| *slot < mark);
    }

    fn bind(&mut self, name: String, slot: u8) {
        self.scopes
            .last_mut()
            .expect("the scope is already open")
            .insert(name, slot);
    }

    fn lookup(&self, name: &str) -> Option<u8> {
        for s in self.scopes.iter().rev() {
            if let Some(&slot) = s.get(name) {
                return Some(slot);
            }
        }
        None
    }

    fn scope(&mut self) {
        self.scopes.push(HashMap::new());
    }

    /// 一个匿名函数要捕获哪些外层变量，各自在外层帧的哪个槽（ADR-082）。
    ///
    /// 收集是**过近似**的：函数体里出现的每个单段名字都算候选，再筛掉
    /// 自己的参数和"在本函数里根本找不到"的（模块级函数、`use` 进来的名字）。
    ///
    /// 过近似是安全的：
    /// - 多收一个 → 建闭包时多一条 `Move`、环境里多一格没人读的值；
    /// - 漏收 → 内层 `lookup` 失败，报"未知的名字"把**合法代码**挡住。
    ///
    /// 两个方向的代价不对称，所以宁可多收。多收的那一格也不会改变语义：
    /// 函数体里 `let x = ...` 会开新作用域遮蔽同名的捕获槽。
    ///
    /// 返回的表按名字排序 —— 外层铺窗口和内层排槽用的是同一张表，顺序必须
    /// 一致；排序只为让 `disasm` / 测试输出可复现。
    fn captures_of(&self, body: &Expr, params: &[Param]) -> Vec<(String, u8)> {
        let mut names = std::collections::BTreeSet::new();
        capture_names(body, &mut names);
        names
            .into_iter()
            .filter(|n| !params.iter().any(|p| p.name == *n))
            .filter_map(|n| self.lookup(&n).map(|s| (n, s)))
            .collect()
    }

    fn drop_scope(&mut self) {
        self.scopes.pop();
    }

    // ------------------------------------------------------------ 发射

    fn emit(&mut self, i: Instr, span: Span) {
        if self
            .lines
            .last()
            .is_none_or(|e| e.line != span.line || e.col != span.col)
        {
            self.lines.push(LineEntry {
                ip: self.code.len() as u32,
                line: span.line,
                col: span.col,
            });
        }
        self.code.push(i);
    }

    fn here(&self) -> usize {
        self.code.len()
    }

    /// 发一条待回填的相对跳转，返回它在 `code` 里的下标。
    fn jump(&mut self, op: Op, cond: u8, span: Span) -> usize {
        let at = self.code.len();
        self.emit(Instr::jump(op, cond, 0), span);
        at
    }

    /// 把 `at` 处的跳转指向当前位置。
    fn patch(&mut self, at: usize) {
        let rel = self.code.len() as i32 - (at as i32 + 1);
        self.code[at].aux = rel as u32;
    }

    fn push_const(&mut self, c: Const) -> u32 {
        self.consts.push(c)
    }

    fn load_const(&mut self, dst: u8, c: Const, span: Span) {
        let idx = self.push_const(c);
        self.emit(Instr::unary(Op::LoadConst, dst, idx), span);
    }

    /// 断言收尾（ADR-027 决定三）：`fails` 里的跳转点全部落到这里。
    ///
    /// 通过 → 把**原值**搬到 `dst`（不是 bool、不是包装）；不通过 → `Panic(msg)`。
    /// `has` 与 `as` 共用这一份，"两者严格对等"才有一处可改的保证：都交原值、
    /// 失败都 panic、消息都在编译期拼好（运行期只负责抛）。
    ///
    /// `pass_jumps` 是提前成功的出口（`as T?` 的 `None` 分支：值合法，跳过类型检查
    /// 直接到末尾），和正常路径的 `Jump` 一起补到 panic 之后。
    /// 逐层验证一个容器的每个元素，直到最内层的标量。
    ///
    /// `array<array<int>>` 要扫两层：外层每个元素是数组，里层每个元素是 int。
    /// `dict<K, V>` 要扫两份：键一遍、值一遍，各自的类型还能再是容器。
    /// 失败跳转收进 `fails`，由调用方的 `assert_tail` 统一 patch 到同一个 panic 块。
    /// 只有容器需要递归；标量那一层的 `IsType` 在这里做，调用方不必再管。
    fn elem_checks(
        &mut self,
        val: u8,
        ty: &rua_analysis::Ty,
        fails: &mut Vec<usize>,
        sp: Span,
    ) -> Result<(), CompileError> {
        match ty {
            rua_analysis::Ty::ArrayOf(inner) => {
                let i = self.alloc()?;
                self.load_const(i, Const::Int(0), sp);
                let one = self.alloc()?;
                self.load_const(one, Const::Int(1), sp);
                let len = self.alloc()?;
                self.emit(Instr::three(Op::ArrayLen, len, val, 0), sp);
                let top = self.here();
                let cond = self.alloc()?;
                self.emit(Instr::three(Op::Lt, cond, i, len), sp);
                let done = self.jump(Op::JumpIfNot, cond, sp);
                let item = self.alloc()?;
                self.emit(Instr::three(Op::ArrayGet, item, val, i), sp);

                self.check_one(item, inner, fails, sp)?;

                self.emit(Instr::three(Op::Add, i, i, one), sp);
                let back = self.jump(Op::Jump, 0, sp);
                // 循环回边是向后跳，`patch` 只会补"跳到当前位置"
                self.code[back].aux = (top as i32 - (back as i32 + 1)) as u32;
                self.patch(done);
            }
            rua_analysis::Ty::DictOf(key, value) => {
                let i = self.alloc()?;
                self.load_const(i, Const::Int(0), sp);
                let one = self.alloc()?;
                self.load_const(one, Const::Int(1), sp);
                let len = self.alloc()?;
                self.emit(Instr::three(Op::DictLen, len, val, 0), sp);
                let top = self.here();
                let cond = self.alloc()?;
                self.emit(Instr::three(Op::Lt, cond, i, len), sp);
                let done = self.jump(Op::JumpIfNot, cond, sp);

                // 键与值各占一个槽：先验键，再验值，两者类型可以完全不同
                // （`dict<string, array<int>>` 的键是标量、值还要再扫一层）。
                let k = self.alloc()?;
                self.emit(Instr::new(Op::DictEntry, k, val, i, 0), sp);
                self.check_one(k, key, fails, sp)?;
                let v = self.alloc()?;
                self.emit(Instr::new(Op::DictEntry, v, val, i, 1), sp);
                self.check_one(v, value, fails, sp)?;

                self.emit(Instr::three(Op::Add, i, i, one), sp);
                let back = self.jump(Op::Jump, 0, sp);
                self.code[back].aux = (top as i32 - (back as i32 + 1)) as u32;
                self.patch(done);
            }
            _ => {}
        }
        Ok(())
    }

    /// 一个元素/键/值：`IsType` 验外层身份，容器再递归进去。
    ///
    /// 外层用**扁平的**容器编号（`array` 与 `array<T>` 都是 `BUILTIN+7`）——
    /// 嵌套深度不上编号，靠递归表达。
    fn check_one(
        &mut self,
        item: u8,
        ty: &rua_analysis::Ty,
        fails: &mut Vec<usize>,
        sp: Span,
    ) -> Result<(), CompileError> {
        use rua_analysis::Ty;
        let tid = match ty {
            Ty::ArrayOf(_) => Ty::Array.type_id(),
            Ty::DictOf(..) => Ty::Dict.type_id(),
            t => t.type_id(),
        };
        // `any` 的元素：没有可验的身份，跳过（`array<any>` 只要求"是个数组"）。
        if tid != 0 {
            let ok = self.alloc()?;
            self.emit(Instr::new(Op::IsType, ok, item, 0, tid), sp);
            fails.push(self.jump(Op::JumpIfNot, ok, sp));
        }
        self.elem_checks(item, ty, fails, sp)
    }

    fn assert_tail(
        &mut self,
        src: u8,
        dst: u8,
        fails: Vec<usize>,
        pass_jumps: Vec<usize>,
        msg: &str,
        sp: Span,
    ) -> Result<(), CompileError> {
        if src != dst {
            self.emit(Instr::new(Op::Move, dst, src, 0, 0), sp);
        }
        let to_end = self.jump(Op::Jump, 0, sp);

        for f in fails {
            self.patch(f);
        }
        let m = self.alloc()?;
        let sid = self.consts.intern_str(msg);
        self.load_const(m, Const::Str(sid), sp);
        self.emit(Instr::unary(Op::Panic, m, 0), sp);

        self.patch(to_end);
        for j in pass_jumps {
            self.patch(j);
        }
        Ok(())
    }

    // ------------------------------------------------------------ 块

    /// 块的值写进 `dst`；块尾不是无分号值语句时写 `None`。
    ///
    /// `want_value == false` 时连那个 `None` 都不写 —— 调用方根本不会读这个槽
    /// （`block_void` 就是），而它每个块都要花掉一条 `LoadNone`。
    fn block_value(&mut self, b: &Block, dst: u8, want_value: bool) -> Result<(), CompileError> {
        self.scope();
        let n = b.stmts.len();
        for (i, stmt) in b.stmts.iter().enumerate() {
            let is_last = i + 1 == n;
            match stmt {
                Stmt::Let(l) => {
                    // 变量槽先占住，再把值算进去 —— 顺序反了会把变量槽
                    // 当成临时值一起回收掉
                    let slot = self.alloc()?;
                    let want = self.resolve_opt(&l.ty);
                    // `let c: column<P> = []`：空列没有行，运行期定不出形状，
                    // 形状只能由标注给出（ADR-090 §6）。这里必须走 `NewColumn`
                    // 而不是"先建空数组"——后者会让 `c.push(p)` 报"这不是列"。
                    if matches!(&want.ty, rua_analysis::Ty::ColumnOf(_))
                        && matches!(&l.value.kind, ExprKind::Array(items) if items.is_empty())
                    {
                        let rua_analysis::Ty::ColumnOf(inner) = &want.ty else {
                            unreachable!()
                        };
                        let ti = self.column_type_index(inner)?;
                        self.emit(Instr::unary(Op::NewColumn, slot, ti as u32), l.span);
                        self.expr_tys.insert(slot, want.ty.clone());
                        self.bind(l.name.clone(), slot);
                        self.slot_types.push((slot, l.name.clone(), want));
                        self.free_to(slot + 1);
                        continue;
                    }
                    // 静态类型必须在**求值前**看（ADR-009 的教训：求值后槽里
                    // 已经是结果，原始字面量的类型就丢了）
                    let from = self.static_ty_of(&l.value);
                    let v = self.expr(&l.value)?;
                    let v = self.coerce_numeric(v, from.as_ref(), &want, l.value.span)?;
                    self.emit(Instr::three(Op::Move, slot, v, 0), l.span);
                    let vty = self
                        .slot_ty(v)
                        .or(from)
                        .or_else(|| self.proven_ty(&l.value));
                    self.emit_check(slot, &want, vty.clone(), l.span);
                    // 变量槽也记一份静态类型：`let p = P { … }` 之后 `p.x`
                    // 要靠它才认得 `p` 是 `P`（否则只剩临时槽有类型，绑到
                    // 变量上就丢了）。变量没有 `let mut`，类型不会变，记一次
                    // 就够了。
                    if let Some(t) = vty {
                        self.expr_tys.insert(slot, t);
                    }
                    self.bind(l.name.clone(), slot);
                    self.slot_types.push((slot, l.name.clone(), want));
                    self.free_to(slot + 1);
                }
                Stmt::Value { expr, semi } => {
                    let mark = self.next;
                    // 只有"块尾 + 无分号"这一种情况，这个值才是块的值。
                    // 其余位置（循环体里的 `if`、带分号的语句）值没人读。
                    let need = is_last && !*semi;
                    let old = self.discard;
                    self.discard = !need;
                    let v = self.expr(expr)?;
                    self.discard = old;
                    if need {
                        self.emit(Instr::three(Op::Move, dst, v, 0), expr.span);
                    }
                    self.free_to(mark);
                }
            }
        }
        if want_value && (n == 0 || !ends_with_value(b)) {
            self.emit(Instr::unary(Op::LoadNone, dst, 0), b.span);
        }
        self.drop_scope();
        Ok(())
    }

    /// 只要副作用、不要值。
    fn block_void(&mut self, b: &Block) -> Result<(), CompileError> {
        let mark = self.next;
        let tmp = self.alloc()?;
        self.block_value(b, tmp, false)?;
        self.free_to(mark);
        Ok(())
    }

    // ------------------------------------------------------------ 表达式

    /// 读一个**只读操作数**：局部变量与 `self` 直接返回它已经占着的槽，
    /// 不复制、不推进 `next`。
    ///
    /// 这是寄存器机省指令的关键：`i < n` 应该是 `Lt r5 r3 r0`，而不是
    /// `Move r6 r3; Move r7 r0; Lt r5 r6 r7`。
    ///
    /// **只用于值只读的位置**（二元运算两侧、条件判断）。调用参数绝对不能用
    /// —— 那里依赖 `expr` 的"返回槽之后 next 紧邻"不变量来拼调用窗口。
    ///
    /// 保守起见只认 `Path` 与 `self`，其它一切退化成 `expr`。
    fn operand(&mut self, e: &Expr) -> Result<u8, CompileError> {
        match &e.kind {
            ExprKind::Path(p) if p.segments.len() == 1 => {
                if let Some(slot) = self.lookup(p.last()) {
                    return Ok(slot);
                }
            }
            ExprKind::SelfValue => {
                if let Some(slot) = self.lookup("self") {
                    return Ok(slot);
                }
            }
            _ => {}
        }
        self.expr(e)
    }

    /// 求值到"新分配的一个槽"并返回它。返回后 `next == 结果槽 + 1`
    /// —— 这个不变量让连续调用 `expr` 天然得到连续槽（调用窗口依赖它）。
    /// `ExprKind::Assign` —— 见 `expr` 的 dispatcher。
    fn expr_assign(&mut self, e: &Expr, dst: u8, mark: u8) -> Result<u8, CompileError> {
        let ExprKind::Assign { op, target, value } = &e.kind else {
            unreachable!("expr_assign only handles Assign")
        };
        // 字段赋值：静态布局已知发 `StoreField`，否则 `SetFieldDyn`。
        // 两条都不经过"槽"，直接写对象里那一格。
        if let ExprKind::Field { obj, name, .. } = &target.kind {
            // 左值先求值：`+=` 也要复用它，顺手拿到静态类型给字段名兜底
            let o = self.expr(obj)?;
            // `slot_ty` 比 `expr_tys.get` 多两条腿：槽就是变量时反查声明
            // 类型（参数槽从没进过 `expr_tys`），以及 `static_ty_of` 认得出
            // 的构造表达式。少了这条，`p.x` 的接收者若命中 `operand` 快路径
            // （直接返回变量槽、不写 `expr_tys`）就拿不到类型，静默退回
            // `GetFieldDyn` —— 编译过了、值也对，只是白丢一次静态下标。
            let ty = self.slot_ty(o).or_else(|| self.static_ty_of(obj));
            let sid = self.field_sym(name, ty.as_ref())?;
            if *op != rua_syntax::ast::AssignOp::Assign {
                // 脱糖成 读 → 算 → 写，`obj` 只求值一次：
                // `a.b.c += 1` 里 `a.b` 求两次既多一次字段读，也会让
                // 带副作用的表达式（`f().n += 1`）跑两遍。
                let cur = self.alloc()?;
                self.read_field(cur, o, name, ty.as_ref(), sid, e.span);
                let v = self.expr(value)?;
                let r = self.alloc()?;
                self.emit(Instr::three(assign_op(*op), r, cur, v), e.span);
                self.write_field(o, r, name, ty.as_ref(), sid, e.span);
                if !self.discard {
                    self.emit(Instr::unary(Op::LoadNone, dst, 0), e.span);
                }
                self.free_to(mark);
                return Ok(dst);
            }
            let v = self.expr(value)?;
            self.write_field(o, v, name, ty.as_ref(), sid, e.span);
            // 语句位置上没人读这个值 —— 别写那条 `LoadNone`
            // （`p.x = ...;` 是循环体里最常见的形状，每轮省一条）。
            if !self.discard {
                self.emit(Instr::unary(Op::LoadNone, dst, 0), e.span);
            }
            self.free_to(mark);
            return Ok(dst);
        }
        // 下标赋值走 `ArraySet`（运行期按 tag 分派 array / dict）：
        // `ArraySet a=容器, b=下标, c=值`
        if let ExprKind::Index { obj, index } = &target.kind {
            if *op != rua_syntax::ast::AssignOp::Assign {
                // 同上：容器和下标各求值一次，`a[i] += 1` 只算一遍 `i`
                let o = self.expr(obj)?;
                let i = self.expr(index)?;
                let cur = self.alloc()?;
                self.emit(Instr::three(Op::ArrayGet, cur, o, i), e.span);
                let v = self.expr(value)?;
                let r = self.alloc()?;
                self.emit(Instr::three(assign_op(*op), r, cur, v), e.span);
                self.emit(Instr::three(Op::ArraySet, o, i, r), e.span);
                if !self.discard {
                    self.emit(Instr::unary(Op::LoadNone, dst, 0), e.span);
                }
                self.free_to(mark);
                return Ok(dst);
            }
            let o = self.expr(obj)?;
            let i = self.expr(index)?;
            let v = self.expr(value)?;
            self.emit(Instr::three(Op::ArraySet, o, i, v), e.span);
            // 同上：语句位置不读返回值，省掉 `d[i] = v;` 的 `LoadNone`
            if !self.discard {
                self.emit(Instr::unary(Op::LoadNone, dst, 0), e.span);
            }
            self.free_to(mark);
            return Ok(dst);
        }
        let slot = self.assign_target(target)?;
        // 捕获是**按值快照**（ADR-082）：改它只改闭包自己那份，外层
        // 那个变量不会动。这种"赋值了但什么都没发生"是最难查的静默
        // 行为，编译期直接拒 —— 真要一份可变副本，在函数体里
        // `let total = total;` 显式拷一份就说得通了。
        if self.capture_slots.contains(&slot) {
            return Err(CompileError::new(
                "cannot assign to a captured variable: a closure captures a snapshot, so writing only changes its own copy and the outer one never sees it (for a mutable copy, start the body with `let new_name = it;`)",
            ));
        }
        // 特化必须先放 self 再求 value：`v += w` 里 value 会从 `dst+1`
        // 起分配，先放 self 再求值，两者才不会撞（否则 `v += w` 变成
        // `v + v`）。
        let ty = self
            .expr_tys
            .get(&slot)
            .cloned()
            .or_else(|| match &target.kind {
                ExprKind::Path(p) if p.segments.len() == 1 => self.var_ty(p.last()),
                _ => None,
            });
        let idx = assign_binop(*op).and_then(|b| self.op_impl_index(ty.as_ref(), b));
        if let Some(idx) = idx {
            // 窗口：`dst` 返回，`dst+1` self，`dst+2` other
            if slot != dst + 1 {
                self.emit(Instr::new(Op::Move, dst + 1, slot, 0, 0), e.span);
            }
            self.free_to(dst + 2);
            if self.next < dst + 2 {
                self.next = dst + 2;
            }
            let a1 = self.alloc()?;
            debug_assert_eq!(a1, dst + 2);
            let v = self.expr(value)?;
            if v != a1 {
                self.emit(Instr::new(Op::Move, a1, v, 0, 0), e.span);
            }
            self.emit(Instr::new(Op::Call, dst, 2, 0, idx as u32), e.span);
            self.emit(Instr::three(Op::Move, slot, dst, 0), e.span);
        } else {
            let v = if pure_operand(value) {
                self.operand(value)?
            } else {
                self.expr(value)?
            };
            match op {
                rua_syntax::ast::AssignOp::Assign => {
                    self.emit(Instr::three(Op::Move, slot, v, 0), e.span);
                    // 只有**标注过的**变量才是契约：未标注的 `let` 在
                    // `slot_types` 里是 `Dynamic`，`emit_check` 会跳过，
                    // 所以 ADR-030 的"赋值放宽"不受影响。
                    let vty = self.slot_ty(v).or_else(|| self.proven_ty(value));
                    if let ExprKind::Path(p) = &target.kind {
                        if let Some(want) = self.annotation_of(p.last()) {
                            self.emit_check(slot, &want, vty, e.span);
                        }
                    }
                }
                other => {
                    let o = assign_op(*other);
                    // 读改写同一个槽：VM 的算术指令先读 `a`、再写 `dst`，
                    // 所以 `dst == a` 安全，省掉一次临时槽 + `Move`。
                    self.emit(Instr::three(o, slot, slot, v), e.span);
                }
            }
        }
        if !self.discard {
            self.emit(Instr::unary(Op::LoadNone, dst, 0), e.span);
        }
        self.free_to(mark);
        Ok(dst)
    }

    /// `ExprKind::For` —— 见 `expr` 的 dispatcher。
    fn expr_for(&mut self, e: &Expr, dst: u8, mark: u8) -> Result<u8, CompileError> {
        let ExprKind::For { bind, iter, body } = &e.kind else {
            unreachable!("expr_for only handles For")
        };
        // `for i in a..b`：区间不进寄存器，直接发计数循环。
        // 区间**当值用**（`let r = 0..3`）仍然不支持（`..` 没有运行期表示），
        // 但 `for` 是唯一真正需要它的地方 —— 在这里配对，`i` 就是 `int`。
        if let ExprKind::Range { .. } = &iter.kind {
            self.for_range(dst, iter, bind, body, e.span)?;
            self.free_to(mark);
            return Ok(dst);
        }
        let it = self.expr(iter)?;
        let it_ty = self
            .expr_tys
            .get(&it)
            .cloned()
            .or_else(|| self.static_ty_of(iter));
        // 三条路：具名类型有 `next` 走静态调用；数组走下标循环；
        // 类型未知（`any`、无形状的函数返回值）**运行期再判断**。
        //
        // 以前第三条路直接当数组，于是 `for x in mk()`（`mk` 返回 `any`，
        // 实际是自定义迭代器）会在运行期报"`len` 需要 array" —— 明明
        // 类型上有 `next`，只是静态看不见（ADR-036）。
        match &it_ty {
            Some(ty @ rua_analysis::Ty::Named(_)) => {
                match self.named_method_index(ty, "next") {
                    Some(idx) => {
                        self.for_iter(dst, it, NextCall::Static(idx), bind, body, e.span)?
                    }
                    None => {
                        return Err(CompileError::new(format!(
                            "`{}` has no `next` method and cannot be used with `for`: to iterate it, write `fn next(self) -> T?`",
                            ty.display()
                        )));
                    }
                }
            }
            Some(rua_analysis::Ty::Array) | Some(rua_analysis::Ty::ArrayOf(_)) => {
                self.for_array(dst, it, bind, body, e.span)?
            }
            Some(rua_analysis::Ty::Dynamic) | Some(rua_analysis::Ty::Object) | None => {
                self.for_dyn(dst, it, bind, body, e.span)?
            }
            Some(t) => {
                return Err(CompileError::new(format!(
                    "`{}` cannot be used with `for`: only arrays and types implementing `next` are iterable",
                    t.display()
                )));
            }
        }
        self.free_to(mark);
        Ok(dst)
    }

    /// `ExprKind::Cast` —— 见 `expr` 的 dispatcher。
    fn expr_cast(&mut self, e: &Expr, dst: u8, mark: u8) -> Result<u8, CompileError> {
        let ExprKind::Cast { expr, ty } = &e.kind else {
            unreachable!("expr_cast only handles Cast")
        };
        let s = self.expr(expr)?;
        let target = TyRef::resolve(ty, self.aliases);

        // 只放行 `any`（以及 `f: "任意文字"` 的空名）。**不能**用
        // `is_dynamic()`：它把 `Ty::Named(_)` 也算"不确定"，于是
        // `x as Point` 会退化成 `Move`，`as` 对用户类型完全失效
        // —— 静默不比、永不 panic，比直接报错更难查。
        if matches!(target.ty, rua_analysis::Ty::Dynamic) {
            // `as any`：无条件通过
            if s != dst {
                self.emit(Instr::new(Op::Move, dst, s, 0, 0), e.span);
            }
        } else {
            let tid: u32 = match &target.ty {
                rua_analysis::Ty::Named(n) => {
                    let short = n.rsplit("::").next().unwrap_or(n);
                    match self.types.by_name(n).or_else(|| self.types.by_name(short)) {
                        Some(i) => self.types.descs[i].type_id.0,
                        None => {
                            // 名字是 trait 时单独说：`Shape` 不是"拼错了"，
                            // 而是它根本不能当 `as` 的目标 —— 运行期没有
                            // trait 身份，`IsType` 永远为假。
                            let is_trait =
                                self.symbols.traits.keys().any(|k| {
                                    k == n || k.rsplit("::").next() == Some(short)
                                });
                            return Err(CompileError::new(if is_trait {
                                format!(
                                    "`as` cannot target trait `{n}`: traits have no runtime identity. To accept a trait object, annotate the parameter `impl {short}`"
                                )
                            } else {
                                format!(
                                    "`as` target type `{n}` is undefined (is it a struct? is the spelling right?)"
                                )
                            }));
                        }
                    }
                }
                t => t.type_id(),
            };

            let ok = self.alloc()?;
            let mut end_jumps: Vec<usize> = Vec::new();

            // `as T?`：`None` 是合法值，原样通过；非 None 才验类型。
            // 没有 `IsNone` 指令，用 `IsType ... 0x101`（`None` 的编号）代替。
            if target.nullable {
                let isn = self.alloc()?;
                self.emit(Instr::new(Op::IsType, isn, s, 0, 0x101), e.span);
                // 不是 None → 落到下面的类型检查
                let skip_none = self.jump(Op::JumpIfNot, isn, e.span);
                if s != dst {
                    self.emit(Instr::new(Op::Move, dst, s, 0, 0), e.span);
                }
                end_jumps.push(self.jump(Op::Jump, 0, e.span));
                self.patch(skip_none);
            }

            self.emit(Instr::new(Op::IsType, ok, s, 0, tid), e.span);
            let mut fails: Vec<usize> = vec![self.jump(Op::JumpIfNot, ok, e.span)];

            // `as array<T>`：外层过了还要逐个验元素，否则 `array<int>` 和
            // `array<string>` 编出来一模一样（元素类型被静默丢掉）。
            // 嵌套容器要**逐层**验 —— `array<array<int>>` 只验"元素是数组"
            // 等于没验内层，静态类型给出的 `g[1][0]: int` 就是假承诺。
            //
            // 用**现有指令**拼内联循环，不加新操作码 —— 主循环体积是
            // 性能项（M3.6 两次实证），为一条冷路径加分支不值。
            // 代价是 O(n)：`as array` 是 O(1)，`as array<int>` 是整段扫描，
            // 嵌套再乘一层。写哪个由调用方选。
            self.elem_checks(s, &target.ty, &mut fails, e.span)?;

            // 收尾交给共用的 `assert_tail`：交原值、失败 panic。
            // 深验的失败和外层失败共用一个 panic 块：`a as array<int>` 里
            // 元素不对时，说"不是 array<int>"虽然在字面上不精确，但比
            // "某个元素不是 int" 更能定位到写错的那一处 —— 用户看的是
            // 自己写下的断言，前半句已经指明他在验什么。
            let msg = format!(
                "`as` assertion failed: this value is not {} (or its elements are not)",
                target.ty.display()
            );
            self.assert_tail(s, dst, fails, end_jumps, &msg, e.span)?;
        }

        // 静态类型从这里**重启**：`x as int` 之后就是 `int`，
        // 后续运算能走整数快路径（AOT/JIT 的入口）。
        self.expr_tys.insert(dst, target.ty);
        self.free_to(mark);
        Ok(dst)
    }

    /// `ExprKind::Closure` —— 见 `expr` 的 dispatcher。
    fn expr_closure(&mut self, e: &Expr, dst: u8, mark: u8) -> Result<u8, CompileError> {
        let ExprKind::Closure { params, ret, body } = &e.kind else {
            unreachable!("expr_closure only handles Closure")
        };
        // 匿名函数 = 一个隐藏的具名函数 + 一个函数值（ADR-008）。
        // 带捕获时多一层环境（ADR-082）：捕获值**按值快照**进闭包，
        // 铺在被调帧参数之后的那几个槽里。
        let k = self.lambdas.len();
        let lname = format!("{}::__lambda_{k}", self.fn_name);
        let mut sub = FnCompiler::new(
            self.index,
            self.types,
            self.names,
            self.symbols,
            self.aliases,
            self.hosts,
            self.type_methods,
            self.handle_ctors,
        );
        sub.fn_name = lname.clone();
        // 闭包体内也可能引用模块常量：沿用外层的类型表才能查到 span 映射。
        sub.types_table = self.types_table;
        // 闭包看得见外层的 `self`：把"我属于哪个类型"一起带过去，
        // 否则 `|x| self.total + x` 里的 `self.total` 找不到字段。
        sub.self_ty = self.self_ty.clone();
        sub.scope();
        for p in params {
            let slot = sub.alloc()?;
            sub.bind(p.name.clone(), slot);
            let st = sub.resolve_opt(&p.ty);
            sub.slot_types.push((slot, p.name.clone(), st));
        }
        // 捕获槽必须紧跟在参数后面：调用方（`op_call_dyn` / `run_nested`）
        // 只按"参数之后连续 n 格"铺环境，不带名字、也不带偏移表。
        let caps = self.captures_of(body, params);
        if !caps.is_empty() {
            sub.scope();
        }
        for (name, outer) in &caps {
            let slot = sub.alloc()?;
            sub.bind(name.clone(), slot);
            sub.capture_slots.insert(slot);
            // 类型跟着外层那个变量走：`total` 是 `dict<string, float>`
            // 的话，闭包里 `total[k]` 也就该是 `float?`。
            let ty = self
                .var_tyref(name)
                .unwrap_or_else(|| TyRef::new(rua_analysis::Ty::Dynamic));
            sub.slot_types.push((slot, name.clone(), ty));
            if let Some(t) = self.expr_tys.get(outer) {
                sub.expr_tys.insert(slot, t.clone());
            }
        }
        // 闭包自己的返回契约：`return` 分支的数值提升 / `?` 能力都要按它来，
        // 不能沿用 `FnCompiler::new` 留下的 `Dynamic`（那是无契约时的默认值）。
        let closure_ret = sub.resolve_opt(ret);
        sub.ret_ty = closure_ret.clone();
        sub.ret_try_ok = ret.as_ref().is_none_or(|t| t.nullable);
        let mut r = sub.expr(body)?;
        // 写了 `-> T` 就和具名函数一样在返回前核一次：标注是契约，
        // 说错了该在编译期被抓，而不是等到调用方拿到错类型的值。
        if let Some(t) = ret {
            let want = sub.resolve_opt(&Some(t.clone()));
            let vty = sub.slot_ty(r).or_else(|| sub.proven_ty(body));
            r = sub.coerce_numeric(r, vty.as_ref(), &want, body.span)?;
            sub.emit_check(r, &want, vty, body.span);
        }
        sub.emit(Instr::unary(Op::Return, r, 0), body.span);
        let f = sub.finish(&lname, params.len() as u8);
        // 外层闭包占下标 k；它体内创建的匿名函数紧随其后，占 k+1 ..。
        // 外层闭包常量池里的哨兵（sub.lambda_fixups）和内层各匿名函数自己的
        // 哨兵表，都要把目标序号整体平移到 self.lambdas 的坐标系。
        let child_base = k + 1;
        let mut outer_fixups = sub.lambda_fixups;
        for (_, target) in &mut outer_fixups {
            *target += child_base;
        }
        self.lambdas.push(LambdaFn {
            func: f,
            fixups: outer_fixups,
        });
        for mut inner in sub.lambdas {
            for (_, target) in &mut inner.fixups {
                *target += child_base;
            }
            self.lambdas.push(inner);
        }
        // 函数下标要等所有具名函数排定才知道，先放哨兵，由 `compile_graph` 回填
        let c = self.consts.push_raw(Const::Func(u32::MAX));
        self.lambda_fixups.push((c, k));
        // 先建一个"窗口"把捕获值排成连续的一段。`base` 之后紧接着
        // 就是它们，`Closure` 读 `base..base+n` 一次搬进环境。
        let base = if caps.is_empty() {
            0
        } else {
            let b = self.alloc()?;
            for _ in 1..caps.len() {
                self.alloc()?;
            }
            for (i, (_, outer)) in caps.iter().enumerate() {
                self.emit(Instr::three(Op::Move, b + i as u8, *outer, 0), e.span);
            }
            b
        };
        self.emit(
            Instr::new(Op::Closure, dst, base, caps.len() as u8, c),
            e.span,
        );
        self.free_to(mark);
        Ok(dst)
    }

    /// `ExprKind::Binary` —— 见 `expr` 的 dispatcher。
    fn expr_binary(&mut self, e: &Expr, dst: u8, mark: u8) -> Result<u8, CompileError> {
        let ExprKind::Binary { op, lhs, rhs } = &e.kind else {
            unreachable!("expr_binary only handles Binary")
        };
        match op {
            BinOp::And | BinOp::Or => {
                let l = self.expr(lhs)?;
                self.emit(Instr::three(Op::Move, dst, l, 0), e.span);
                let skip = if *op == BinOp::And {
                    self.jump(Op::JumpIfNot, dst, e.span)
                } else {
                    self.jump(Op::JumpIf, dst, e.span)
                };
                let r = self.expr(rhs)?;
                self.emit(Instr::three(Op::Move, dst, r, 0), e.span);
                self.patch(skip);
            }
            _ => {
                // 运算符重载：左操作数是具名 struct、且有对应的
                // `add`/`sub`/... 方法 → 直接发 `Call`，和 ADR-009 的
                // Display 特化同构，零新指令。
                //
                // 查不到就退回 `Op::Add`（既有行为：内建类型走这条路，
                // 没实现 trait 的对象在运行期报 `TypeMismatch`）。
                //
                // 先求左边：`(a + b) + b` 这种链式里，左边的类型不在
                // `static_ty_of` 的认知里，只能看已经落到槽上的标注。
                let l = if pure_operand(lhs) {
                    self.operand(lhs)?
                } else {
                    self.expr(lhs)?
                };
                let lt = self
                    .expr_tys
                    .get(&l)
                    .cloned()
                    .or_else(|| self.static_ty_of(lhs));
                if let Some(idx) = self.op_impl_index(lt.as_ref(), *op) {
                    let want = lt.clone().expect("op_impl_index only accepts named types");
                    // 右操作数要和 `add` 的第二个形参对得上。对不上还硬调
                    // 进去，只会在函数体里靠字段名撞运气 —— 两个类型恰好都有
                    // `x` 时静默算出错的值（`p + q` 得到 `p.x + q.x`）。
                    if let (Some(method), rua_analysis::Ty::Named(lname)) =
                        (op_method(*op), &want)
                    {
                        if let Some(rua_analysis::Ty::Named(rname)) = self.static_ty_of(rhs) {
                            if let Some(p) = self.types.op_param_of(lname, method) {
                                // 形参那一侧是 `qualify_name` 拼出的全名
                                // （`模块::Vec2`），右操作数这一侧是字面量写下
                                // 的裸名（`Vec2`）。同一个类型，两种写法 ——
                                // 比字符串会让 `p + q` 声称自己类型不匹配。
                                if !self.types.same_type(&rname, p) {
                                    return Err(CompileError::new(format!(
                                        "the second parameter of `{method}` is `{p}`, found `{rname}` here"
                                    )));
                                }
                            }
                        }
                    }
                    // 窗口：`dst` 返回，`dst+1` self，`dst+2` other
                    if l != dst + 1 {
                        self.emit(Instr::new(Op::Move, dst + 1, l, 0, 0), e.span);
                    }
                    // `dst+1` 已被 self 占住：先把水位压到 `dst+2`（丢掉左边
                    // 求值时的临时槽），再保证不低于它 —— 右侧才会是 `dst+2`。
                    self.free_to(dst + 2);
                    if self.next < dst + 2 {
                        self.next = dst + 2;
                    }
                    let a1 = self.alloc()?;
                    debug_assert_eq!(a1, dst + 2);
                    let rv = self.expr(rhs)?;
                    if rv != a1 {
                        self.emit(Instr::new(Op::Move, a1, rv, 0, 0), e.span);
                    }
                    self.emit(Instr::new(Op::Call, dst, 2, 0, idx as u32), e.span);
                    // 收尾按运算种类：算术直接就是结果（同类型），比较要落到 bool。
                    // `eq` 已经返回 bool；`cmp` 返回 -1/0/1，得再和 0 比一次。
                    // 这一步不新增操作码 —— `Not` / `Lt` / `Le` / `Gt` / `Ge` 都在。
                    match op {
                        BinOp::Eq => {
                            self.expr_tys.insert(dst, rua_analysis::Ty::Bool);
                        }
                        BinOp::Ne => {
                            self.emit(Instr::new(Op::Not, dst, dst, 0, 0), e.span);
                            self.expr_tys.insert(dst, rua_analysis::Ty::Bool);
                        }
                        BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
                            let zero = self.alloc()?;
                            self.load_const(zero, Const::Int(0), e.span);
                            let o = bin_op(*op);
                            self.emit(Instr::three(o, dst, dst, zero), e.span);
                            self.expr_tys.insert(dst, rua_analysis::Ty::Bool);
                        }
                        _ => {
                            self.expr_tys.insert(dst, want);
                        }
                    }
                } else {
                    // 两侧都"纯"（不读堆、不写任何槽）时可以直接引用操作数槽。
                    // 只要有一侧有副作用就必须都走 `expr`：`x + (x = 1)` 这种
                    // 写法里，直接引用会让左边的 `x` 读到右边执行之后的新值。
                    let r = if pure_operand(rhs) {
                        self.operand(rhs)?
                    } else {
                        self.expr(rhs)?
                    };
                    let o = bin_op(*op);
                    self.emit(Instr::three(o, dst, l, r), e.span);
                }
            }
        }
        self.free_to(mark);
        Ok(dst)
    }

    /// `ExprKind::Has` —— 见 `expr` 的 dispatcher。
    fn expr_has(&mut self, e: &Expr, dst: u8, mark: u8) -> Result<u8, CompileError> {
        let ExprKind::Has { expr: value, trait_name } = &e.kind else {
            unreachable!("expr_has only handles Has")
        };
        let v = self.expr(value)?;
        // 结果的静态类型 = 被断言值的静态类型（trait 不是类型，收窄不了）
        let vt = self
            .expr_tys
            .get(&v)
            .cloned()
            .unwrap_or(rua_analysis::Ty::Dynamic);
        // analysis 已经校验过这个名字存在，这里只取末段 —— 运行期
        // `descriptor.traits` 存的就是末段。
        let short = trait_name.rsplit("::").next().unwrap_or(trait_name);
        let sid = self.consts.intern_str(short);

        // 窗口是 `base`（返回值）/ `base+1`（值）/ `base+2`（trait 名）。
        // 不假设 `expr(value)` 的返回槽紧邻 `dst` —— 结构体字面量会多占
        // 临时槽，所以另开三个连续槽，结果再搬回 `dst`。
        let base = self.alloc()?;
        let a0 = self.alloc()?;
        let a1 = self.alloc()?;
        debug_assert_eq!(a0, base + 1, "the `has` argument must follow the return value");
        debug_assert_eq!(a1, base + 2, "the two `has` arguments must be contiguous");
        if v != a0 {
            self.emit(Instr::new(Op::Move, a0, v, 0, 0), e.span);
        }
        self.load_const(a1, Const::Str(sid), e.span);
        self.emit(
            call_builtin(base, 2, rua_bytecode::Builtin::Implements),
            e.span,
        );

        // 失败跳、成功顺序走到收尾 —— 与 `as` 走同一个 `assert_tail`，
        // 两者严格对等（ADR-027 决定三）。
        let fail = self.jump(Op::JumpIfNot, base, e.span);
        let msg = format!("`has` assertion failed: this value does not implement {}", trait_name);
        self.assert_tail(v, dst, vec![fail], Vec::new(), &msg, e.span)?;

        self.expr_tys.insert(dst, vt);
        self.free_to(mark);
        Ok(dst)
    }

    fn expr(&mut self, e: &Expr) -> Result<u8, CompileError> {
        let dst = self.alloc()?;
        let mark = dst + 1;
        match &e.kind {
            // ADR-067 的 B1 只做到"能解析、能静态检查"，还没有 `Op::Await`：
            // 这里明确报错，而不是把它当普通表达式静默编过去。
            // `await`（ADR-067 B3）：操作数编进一个槽，再交给 `Op::Await`。
            // 挂起尚未实现 —— 现在只支持"已经完成的 Future"，未完成的由 VM 报错。
            ExprKind::Await(inner) => {
                let src = self.expr(inner)?;
                self.emit(Instr::new(Op::Await, dst, src, 0, 0), e.span);
            }
            ExprKind::Int(v) => self.load_const(dst, Const::Int(*v), e.span),
            ExprKind::Float(v) => self.load_const(dst, Const::Float(*v), e.span),
            ExprKind::Str(s) => {
                if let Some(text) = single_text(s) {
                    let idx = self.consts.intern_str(&text);
                    self.load_const(dst, Const::Str(idx), e.span);
                } else {
                    self.interp(s, dst, e.span)?;
                }
            }
            ExprKind::Lit(lit) => match lit {
                Lit::Bool(b) => self.emit(Instr::new(Op::LoadBool, dst, *b as u8, 0, 0), e.span),
                Lit::None => self.emit(Instr::unary(Op::LoadNone, dst, 0), e.span),
            },
            ExprKind::Interp(pieces) => {
                self.interp_pieces(pieces, dst, e.span)?;
            }

            ExprKind::Path(p) => {
                // 分析阶段已把常量引用解析到具体值（按表达式 span 记录在
                // 类型表里）。这里直接发字面量，不再重复解析 `use` / 模块前缀。
                if let Some(value) = self
                    .types_table
                    .and_then(|t| t.const_value(e.span))
                    .cloned()
                {
                    match value {
                        rua_analysis::ConstValue::None => {
                            self.emit(Instr::unary(Op::LoadNone, dst, 0), e.span);
                        }
                        rua_analysis::ConstValue::Bool(b) => {
                            self.emit(Instr::new(Op::LoadBool, dst, b as u8, 0, 0), e.span);
                        }
                        rua_analysis::ConstValue::Int(v) => {
                            self.load_const(dst, Const::Int(v), e.span);
                        }
                        rua_analysis::ConstValue::Float(v) => {
                            self.load_const(dst, Const::Float(v), e.span);
                        }
                        rua_analysis::ConstValue::Str(s) => {
                            let idx = self.consts.intern_str(&s);
                            self.load_const(dst, Const::Str(idx), e.span);
                        }
                    }
                    return Ok(dst);
                }
                let name = p.last();
                if p.segments.len() == 1 {
                    if let Some(slot) = self.lookup(name) {
                        self.emit(Instr::three(Op::Move, dst, slot, 0), e.span);
                        if let Some(t) = self.var_ty(name) {
                            self.expr_tys.insert(dst, t);
                        }
                        return Ok(dst);
                    }
                }
                // `Suit::Hearts`：enum 变体的构造
                if let Some((ti, tag)) = self.enum_variant_of_path(p) {
                    self.variant_unit(dst, ti, tag, e.span)?;
                    // 构造用了一个临时槽装 tag 常量，必须还回去 —— 调用窗口
                    // 依赖 `next == dst + 1`，多占一个槽会让后面的实参错位。
                    self.free_to(mark);
                    return Ok(dst);
                }
                // 函数名 → 函数值（一等公民，§8.5 的 `Const::Func`）
                let Some(idx) = self.index.resolve(p) else {
                    // enum 名写对了、变体名写错时，报"没有这个变体"比"未知的函数"
                    // 有用得多
                    if let Some((en, var)) = split_variant(&p.segments)
                        && let Some(info) = self.symbols.enum_info(&en)
                    {
                        let have: Vec<&str> =
                            info.variants.iter().map(|v| v.name.as_str()).collect();
                        return Err(CompileError::new(format!(
                            "enum `{en}` has no variant `{var}` (it has: {})",
                            have.join(", ")
                        )));
                    }
                    return Err(CompileError::new(format!(
                        "unknown name `{}` (neither a local variable nor a visible function)",
                        p.segments.join("::")
                    )));
                };
                self.load_const(dst, Const::Func(idx as u32), e.span);
            }
            ExprKind::SelfValue => {
                let slot = self
                    .lookup("self")
                    .ok_or_else(|| CompileError::new("`self` only exists inside impl methods"))?;
                self.emit(Instr::three(Op::Move, dst, slot, 0), e.span);
            }

            ExprKind::Unary { op, rhs } => {
                let v = self.expr(rhs)?;
                let o = match op {
                    UnOp::Neg => Op::Neg,
                    UnOp::Not => Op::Not,
                };
                self.emit(Instr::three(o, dst, v, 0), e.span);
            }

            ExprKind::Binary { .. } => return self.expr_binary(e, dst, mark),

            ExprKind::Assign { .. } => return self.expr_assign(e, dst, mark),

            ExprKind::Index { obj, index } => {
                let a = self.expr(obj)?;
                let i = self.expr(index)?;
                self.emit(Instr::three(Op::ArrayGet, dst, a, i), e.span);
            }

            ExprKind::Call { callee, args } => {
                self.call(dst, callee, args, e.span)?;
            }

            ExprKind::Array(items) => {
                self.emit(
                    Instr::new(Op::NewArray, dst, items.len() as u8, 0, 0),
                    e.span,
                );
                for it in items {
                    let v = self.expr(it)?;
                    self.emit(Instr::three(Op::ArrayPush, dst, v, 0), e.span);
                }
            }

            // `#{ k: v }`：`NewDict` 一次，然后逐对 `DictSet`。
            // 顺序就是源码顺序，所以打印 / 迭代都按写的顺序来。
            ExprKind::Dict(pairs) => {
                self.emit(
                    Instr::new(Op::NewDict, dst, pairs.len() as u8, 0, 0),
                    e.span,
                );
                for (k, v) in pairs {
                    let kk = self.expr(k)?;
                    let vv = self.expr(v)?;
                    self.emit(Instr::three(Op::DictSet, dst, kk, vv), e.span);
                }
            }

            ExprKind::Block(b) => self.block_value(b, dst, true)?,

            ExprKind::If { cond, then, else_ } => {
                let c = self.operand(cond)?;
                let to_else = self.jump(Op::JumpIfNot, c, e.span);
                // 整个 `if` 的值没人要时（`if c { s = ...; }` 这种语句），
                // 两个分支都别写值 —— 每个分支能省一条 `LoadNone` / `Move`。
                if self.discard {
                    let old = self.discard;
                    self.block_void(then)?;
                    let to_end = self.jump(Op::Jump, 0, e.span);
                    self.patch(to_else);
                    if let Some(el) = else_ {
                        self.expr(el)?;
                    }
                    self.discard = old;
                    self.patch(to_end);
                } else {
                    self.block_value(then, dst, true)?;
                    let to_end = self.jump(Op::Jump, 0, e.span);
                    self.patch(to_else);
                    match else_ {
                        Some(el) => {
                            let v = self.expr(el)?;
                            self.emit(Instr::three(Op::Move, dst, v, 0), e.span);
                        }
                        None => self.emit(Instr::unary(Op::LoadNone, dst, 0), e.span),
                    }
                    self.patch(to_end);
                }
            }

            ExprKind::Match { scrutinee, arms } => {
                self.match_expr(scrutinee, arms, dst, e.span)?;
            }

            ExprKind::While { cond, body } => {
                let start = self.here();
                let c = self.operand(cond)?;
                let to_end = self.jump(Op::JumpIfNot, c, e.span);
                self.loops.push(LoopCtx {
                    breaks: Vec::new(),
                    continues: Vec::new(),
                });
                self.block_void(body)?;
                let ctx = self.loops.pop().expect("just pushed");
                for at in ctx.continues {
                    self.patch(at);
                }
                // 循环回边：GC 的 gen0 检查点（§8.5 `GcCheck`）
                self.emit(Instr::unary(Op::GcCheck, 0, 0), e.span);
                let back = self.jump(Op::Jump, 0, e.span);
                self.code[back].aux = (start as i32 - (back as i32 + 1)) as u32;
                self.patch(to_end);
                for at in ctx.breaks {
                    self.patch(at);
                }
                self.emit(Instr::unary(Op::LoadNone, dst, 0), e.span);
            }

            ExprKind::Loop { body } => {
                let start = self.here();
                self.loops.push(LoopCtx {
                    breaks: Vec::new(),
                    continues: Vec::new(),
                });
                self.block_void(body)?;
                let ctx = self.loops.pop().expect("just pushed");
                for at in ctx.continues {
                    self.patch(at);
                }
                self.emit(Instr::unary(Op::GcCheck, 0, 0), e.span);
                let back = self.jump(Op::Jump, 0, e.span);
                self.code[back].aux = (start as i32 - (back as i32 + 1)) as u32;
                for at in ctx.breaks {
                    self.patch(at);
                }
                self.emit(Instr::unary(Op::LoadNone, dst, 0), e.span);
            }

            ExprKind::For { .. } => return self.expr_for(e, dst, mark),

            ExprKind::Return(v) => match v {
                Some(v) => {
                    let from = self.static_ty_of(v);
                    let s = self.expr(v)?;
                    let want = self.ret_ty.clone();
                    let s = self.coerce_numeric(s, from.as_ref(), &want, v.span)?;
                    let s = if self.in_async {
                        let h = self.alloc()?;
                        self.emit(Instr::new(Op::MakeFuture, h, s, 0, 0), e.span);
                        h
                    } else {
                        s
                    };
                    self.emit(Instr::unary(Op::Return, s, 0), e.span);
                }
                // `async fn` 里裸 `return;` 也要给 Future<None>，不能漏成裸 None ——
                // 漏了的那条路径下游 await 会拿到一个"不是句柄"的值。
                None => {
                    if self.in_async {
                        let n = self.alloc()?;
                        self.emit(Instr::unary(Op::LoadNone, n, 0), e.span);
                        let h = self.alloc()?;
                        self.emit(Instr::new(Op::MakeFuture, h, n, 0, 0), e.span);
                        self.emit(Instr::unary(Op::Return, h, 0), e.span);
                    } else {
                        self.emit(Instr::new(Op::ReturnNone, 0, 0, 0, 0), e.span);
                    }
                }
            },
            ExprKind::Break(v) => {
                // 循环不产生值（静态侧同一条规则）：`break v` 的 `v` 求值完就没了。
                // 编译期就该拦住，不能让静态以为 `loop { break 5 }` 是 `int`。
                if v.is_some() {
                    return Err(CompileError::new(
                        "a loop cannot produce a value: `break` takes no value (`for` / `while` / `loop` only break out)",
                    ));
                }
                let at = self.jump(Op::Jump, 0, e.span);
                self.loops
                    .last_mut()
                    .ok_or_else(|| CompileError::new("`break` outside a loop"))?
                    .breaks
                    .push(at);
            }
            ExprKind::Continue => {
                let at = self.jump(Op::Jump, 0, e.span);
                self.loops
                    .last_mut()
                    .ok_or_else(|| CompileError::new("`continue` outside a loop"))?
                    .continues
                    .push(at);
            }

            ExprKind::Range { .. } => {
                return Err(CompileError::new(
                    "a `..` range is only allowed in `for`: `for i in 0..n` compiles to a counting loop, but using the range itself as a value (`let r = 0..3`) has no runtime representation yet",
                ));
            }
            ExprKind::Field { obj, name, .. } => {
                // 读字段只读一次接收者，**视图和算术操作数一样可以直接用变量的槽**：
                // `GetFieldDyn dst, b` 立刻读 `b`，中间没有任何写入，不需要那份拷贝。
                // `p.x` 因此从 `Move r11 r2; GetFieldDyn r10 r11` 变成
                // `GetFieldDyn r10 r2` —— 对象基准里每轮省两条 `Move`。
                let o = if pure_operand(obj) {
                    self.operand(obj)?
                } else {
                    self.expr(obj)?
                };
                self.check_not_none(o, obj, e.span);
                // 接收者常常直接命中变量槽（`pure_operand` 快路径不写 `expr_tys`），
                // 所以类型这一侧必须走 `slot_ty` 的完整反查，否则静态下标发不出去。
                let ty = self.slot_ty(o).or_else(|| self.static_ty_of(obj));
                let sid = self.field_sym(name, ty.as_ref())?;
                self.read_field(dst, o, name, ty.as_ref(), sid, e.span);
            }
            ExprKind::MethodCall {
                recv, name, args, ..
            } => {
                self.method_call(dst, recv, name, args, e.span)?;
            }
            ExprKind::StructLit { path, fields } => {
                self.struct_lit(dst, path, fields, e.span)?;
            }
            ExprKind::Try(inner) => {
                if !self.ret_try_ok {
                    return Err(CompileError::new(
                        "`?` is only allowed in functions whose return type is nullable (`T?` / `any?`)",
                    ));
                }
                // 静态已经证明非空（`int` / `str` / 具名……）：`?` 恒真，
                // 只剩一次搬值，`TryPropagate` 直接省掉（ADR-025 §5）。
                // 这条不改变语义 —— `as` 是断言，静态类型为 `int` 的槽里
                // 不可能装着 `None`。
                let trivial = self.try_is_trivial(inner);
                let t = self.expr(inner)?;
                if trivial {
                    if t != dst {
                        self.emit(Instr::new(Op::Move, dst, t, 0, 0), e.span);
                    }
                    if let Some(ty) = self.expr_tys.get(&t).cloned() {
                        self.expr_tys.insert(dst, ty);
                    }
                } else {
                    self.emit(Instr::new(Op::TryPropagate, dst, t, 0, 0), e.span);
                }
            }
            // `x has Shape`：调一次内建 `Implements`，false 就 `Panic`。
            //
            // 零新指令 —— 断言和查询共用同一份实现，主循环一行不增（M3.6：
            // 主循环体积是性能项，为冷路径加分支已被两次实测否决）。
            // 代价是走一趟 `call_builtin`，比专用指令贵；`as`/`has` 都是冷路径。
            ExprKind::Has { .. } => return self.expr_has(e, dst, mark),

            // `e as T` —— 运行期类型断言（ADR-012）。
            //
            // 生成三条：`IsType` 判身份 → 不匹配就 `Panic` → 匹配直接搬值。
            // `any`（= `Dynamic`）是唯一不需要检查的目标：什么值都是 any，
            // `x as any` 只是给编译器一个"到此为止"的标记。
            //
            // 为什么值能直接 `Move`：Rua 的 `any` 就是 `Value` 本身，
            // 没有额外装箱层，断言不改变表示，只改变**编译器看到的类型**。
            ExprKind::Cast { .. } => return self.expr_cast(e, dst, mark),
            ExprKind::Closure { .. } => return self.expr_closure(e, dst, mark),
        }
        self.free_to(mark);
        Ok(dst)
    }

    /// `for x in arr`：数组的索引循环。`break` / `continue` 走同一套补丁表。
    fn for_array(
        &mut self,
        dst: u8,
        arr: u8,
        bind: &str,
        body: &rua_syntax::ast::Block,
        sp: Span,
    ) -> Result<(), CompileError> {
        let idx = self.alloc()?;
        self.load_const(idx, Const::Int(0), sp);
        let one = self.alloc()?;
        self.load_const(one, Const::Int(1), sp);
        let start = self.here();
        let len = self.alloc()?;
        self.emit(Instr::three(Op::ArrayLen, len, arr, 0), sp);
        let cond = self.alloc()?;
        self.emit(Instr::three(Op::Lt, cond, idx, len), sp);
        let to_end = self.jump(Op::JumpIfNot, cond, sp);

        self.loops.push(LoopCtx {
            breaks: Vec::new(),
            continues: Vec::new(),
        });
        self.scope();
        let elem = self.alloc()?;
        self.emit(Instr::three(Op::ArrayGet, elem, arr, idx), sp);
        let b = self.alloc()?;
        self.emit(Instr::three(Op::Move, b, elem, 0), sp);
        self.bind(bind.to_string(), b);
        self.slot_types
            .push((b, bind.to_string(), TyRef::new(rua_analysis::Ty::Dynamic)));
        self.block_void(body)?;
        self.drop_scope();
        let ctx = self.loops.pop().expect("just pushed");
        for at in ctx.continues {
            self.patch(at);
        }

        self.emit(Instr::unary(Op::GcCheck, 0, 0), sp);
        self.emit(Instr::three(Op::Add, idx, idx, one), sp);
        let back = self.jump(Op::Jump, 0, sp);
        self.code[back].aux = (start as i32 - (back as i32 + 1)) as u32;
        self.patch(to_end);
        for at in ctx.breaks {
            self.patch(at);
        }
        self.emit(Instr::unary(Op::LoadNone, dst, 0), sp);
        Ok(())
    }

    /// `for i in a..b` / `a..=b`：区间不物化成值，直接发"计数 + 比较"的循环。
    ///
    /// 为什么不在 VM 里加一个 `Range` 值：区间唯一的用途就是 `for`，做成值之后
    /// 还要为它定义比较、相等、`len`、序列化 —— 全是为了支持 `let r = 0..3`
    /// 这种没人写的东西。放在 emit 里配对，区间就是**零成本**的循环语法糖：
    ///
    /// ```text
    /// cur = a        ; 起点只求值一次
    /// lim = b        ; 终点只求值一次（`b` 里有函数调用也不会每轮重算）
    /// top: Lt c, cur, lim
    ///      JumpIfNot c -> end
    ///      <循环体，`i` 就是 cur 的拷贝>
    ///      Add cur, cur, 1
    ///      Jump -> top
    /// end: LoadNone
    /// ```
    ///
    /// 起点大于终点时一轮都不进（和 Rust 一致）。`break` / `continue` 复用
    /// 现成的 `LoopCtx`：`continue` 补到自增那条上，语义就是"跳过这一轮"。
    fn for_range(
        &mut self,
        dst: u8,
        iter: &Expr,
        bind: &str,
        body: &rua_syntax::ast::Block,
        sp: Span,
    ) -> Result<(), CompileError> {
        let ExprKind::Range { start, end, inclusive } = &iter.kind else {
            return Err(CompileError::new("`for_range` only accepts ranges"));
        };
        let inclusive = *inclusive;
        // 开放区间没有终点，`for` 不知道停在哪 —— 与其静默死循环，不如当场报
        let Some(end) = end else {
            return Err(CompileError::new(
                "the `for` range needs an end: `0..n` or `0..=n` (`0..` has no stopping point)",
            ));
        };
        let cur = self.alloc()?;
        match start {
            Some(s) => {
                let v = self.expr(s)?;
                self.emit(Instr::three(Op::Move, cur, v, 0), s.span);
            }
            None => self.load_const(cur, Const::Int(0), sp),
        }
        let lim = self.alloc()?;
        let v = self.expr(end)?;
        self.emit(Instr::three(Op::Move, lim, v, 0), end.span);
        let one = self.alloc()?;
        self.load_const(one, Const::Int(1), sp);

        let top = self.here();
        let cond = self.alloc()?;
        let test = if inclusive { Op::Le } else { Op::Lt };
        self.emit(Instr::three(test, cond, cur, lim), sp);
        let to_end = self.jump(Op::JumpIfNot, cond, sp);

        self.loops.push(LoopCtx {
            breaks: Vec::new(),
            continues: Vec::new(),
        });
        self.scope();
        let b = self.alloc()?;
        self.emit(Instr::three(Op::Move, b, cur, 0), sp);
        self.bind(bind.to_string(), b);
        self.slot_types
            .push((b, bind.to_string(), TyRef::new(rua_analysis::Ty::Int)));
        self.block_void(body)?;
        self.drop_scope();
        let ctx = self.loops.pop().expect("just pushed");
        for at in ctx.continues {
            self.patch(at);
        }

        self.emit(Instr::unary(Op::GcCheck, 0, 0), sp);
        self.emit(Instr::three(Op::Add, cur, cur, one), sp);
        let back = self.jump(Op::Jump, 0, sp);
        self.code[back].aux = (top as i32 - (back as i32 + 1)) as u32;
        self.patch(to_end);
        for at in ctx.breaks {
            self.patch(at);
        }
        self.emit(Instr::unary(Op::LoadNone, dst, 0), sp);
        Ok(())
    }

    /// `for x in <类型未知的值>`：数组还是迭代器，运行期才知道。
    ///
    /// 生成一次 `IsType` 判定，两条分支各自是一份完整循环：
    ///
    /// ```text
    /// IsType t, it, array      ; 是数组吗
    /// JumpIfNot t -> dyn       ; 不是就试 `next`
    /// <下标循环>
    /// Jump -> end
    /// dyn:
    /// <调 `next` 的循环，找不到方法就报错>
    /// end:
    /// ```
    ///
    /// 代码体积翻倍，但只有"静态看不见类型"的 `for` 付这个代价；分支在循环外，
    /// 每轮不多判一次（ADR-036）。
    fn for_dyn(
        &mut self,
        dst: u8,
        it: u8,
        bind: &str,
        body: &rua_syntax::ast::Block,
        sp: Span,
    ) -> Result<(), CompileError> {
        let next = self.symbol("next")?;
        let is_arr = self.alloc()?;
        self.emit(
            Instr::new(Op::IsType, is_arr, it, 0, rua_analysis::Ty::Array.type_id()),
            sp,
        );
        let to_dyn = self.jump(Op::JumpIfNot, is_arr, sp);
        self.for_array(dst, it, bind, body, sp)?;
        let to_end = self.jump(Op::Jump, 0, sp);
        self.patch(to_dyn);
        self.for_iter(dst, it, NextCall::Dynamic(next), bind, body, sp)?;
        self.patch(to_end);
        Ok(())
    }

    /// `for x in it`：迭代器协议（ADR-027）。每轮调 `next()`，拿到 `None` 就停。
    ///
    /// 要求 `next` 返回 `T?`（分析层已查），所以"结束"就是"值是 `None`"——
    /// 不需要计数，也不需要哨兵值。`0x101` 是 `None` 的 type_id，`IsType` 是
    /// 现成指令，不新增操作码。
    ///
    /// 自定义集合只要写一个 `fn next(self) -> T?` 就能 `for`，不用 `impl` 任何
    /// trait：`for` 是语法结构，不是泛型调用，没有 bound 需要满足（ADR-027）。
    fn for_iter(
        &mut self,
        dst: u8,
        it: u8,
        next: NextCall,
        bind: &str,
        body: &rua_syntax::ast::Block,
        sp: Span,
    ) -> Result<(), CompileError> {
        // `Call` 的窗口是"返回值在 a、接收者在 a+1"，两个槽必须相邻
        let v = self.alloc()?;
        let recv = self.alloc()?;
        debug_assert_eq!(recv, v + 1, "the `next` receiver must follow the return value");

        let start = self.here();
        self.emit(Instr::new(Op::Move, recv, it, 0, 0), sp);
        match next {
            NextCall::Static(idx) => {
                self.emit(Instr::new(Op::Call, v, 1, 0, idx as u32), sp);
            }
            NextCall::Dynamic(sym) => {
                // 按接收者的 descriptor 找 `next`：`b` 是 argc（含接收者），
                // `aux` 是方法名。找不到就是"这个类型没有 `next`"，运行期报错。
                self.emit(Instr::new(Op::CallMethodDyn, v, 1, 0, sym.0), sp);
            }
        }

        let isn = self.alloc()?;
        self.emit(Instr::new(Op::IsType, isn, v, 0, 0x101), sp);
        let to_end = self.jump(Op::JumpIf, isn, sp);

        self.loops.push(LoopCtx {
            breaks: Vec::new(),
            continues: Vec::new(),
        });
        self.scope();
        let b = self.alloc()?;
        self.emit(Instr::new(Op::Move, b, v, 0, 0), sp);
        self.bind(bind.to_string(), b);
        self.slot_types
            .push((b, bind.to_string(), TyRef::new(rua_analysis::Ty::Dynamic)));
        self.block_void(body)?;
        self.drop_scope();
        let ctx = self.loops.pop().expect("just pushed");
        for at in ctx.continues {
            self.patch(at);
        }

        self.emit(Instr::unary(Op::GcCheck, 0, 0), sp);
        let back = self.jump(Op::Jump, 0, sp);
        self.code[back].aux = (start as i32 - (back as i32 + 1)) as u32;
        self.patch(to_end);
        for at in ctx.breaks {
            self.patch(at);
        }
        self.emit(Instr::unary(Op::LoadNone, dst, 0), sp);
        Ok(())
    }

    fn assign_target(&mut self, target: &Expr) -> Result<u8, CompileError> {
        match &target.kind {
            ExprKind::Path(p) => self
                .lookup(p.last())
                .ok_or_else(|| CompileError::new(format!("assignment target `{}` is undefined", p.last()))),
            _ => Err(CompileError::new(
                "only variables can be assigned (field and index assignment arrive with the object model)",
            )),
        }
    }

    // ------------------------------------------------------------ 调用

    /// 运算符重载在 emit 侧的判据：左操作数是具名 struct、且全图有
    /// `Type::add` 这类方法时，返回该函数的全局下标。
    ///
    /// 两边都看：左边定"走不走重载"，右边定"形参对不对"（`op_param_of`）。
    /// 右边类型未知（`any`、跨模块调用的返回值）时放行，交给运行期。
    fn op_impl_index(&self, ty: Option<&rua_analysis::Ty>, op: BinOp) -> Option<usize> {
        let method = op_method(op)?;
        self.named_method_index(ty?, method)
    }

    /// 具名类型上的方法下标：`Named(n)` + 全图有 `n::方法`。
    ///
    /// 运算符重载和 `for` 的迭代器协议共用这一份 —— 两者都是"按左值/接收者的
    /// 静态类型静态定下要调谁"，判据必须一致，否则同一对类型在 `+` 和 `for`
    /// 里表现不同。
    fn named_method_index(&self, ty: &rua_analysis::Ty, method: &str) -> Option<usize> {
        let rua_analysis::Ty::Named(n) = ty else {
            return None;
        };
        // 本模块直查最快：键就是 `Vec2::add`（单模块时全名本就是短名）
        if let Some(&idx) = self.index.methods.get(&format!("{n}::{method}")) {
            return Some(idx);
        }
        // `by_module` 的键是 `(模块, "目标::方法")`。目标补上模块前缀就是
        // 类型的全名，能精确区分跨模块同名类型；补不出来（target 是裸名、
        // 类型在别的模块）时退回末段匹配，与裸名解析一致。
        let short = n.rsplit("::").next().unwrap_or(n.as_str());
        let mut exact: Option<usize> = None;
        let mut loose: Option<(&str, usize)> = None;
        for ((from, local), &idx) in self.index.by_module.iter() {
            let Some((target, mname)) = local.rsplit_once("::") else {
                continue;
            };
            if mname != method {
                continue;
            }
            if target.rsplit("::").next().unwrap_or(target) != short {
                continue;
            }
            let full = if from.is_empty() {
                target.to_string()
            } else {
                format!("{from}::{target}")
            };
            if full == *n {
                exact = Some(idx);
            } else if loose.is_none_or(|(m, _)| from.as_str() < m) {
                loose = Some((from.as_str(), idx));
            }
        }
        exact.or_else(|| loose.map(|(_, idx)| idx))
    }

    /// 调用分三种，优先级从高到低：
    ///
    /// 1. **静态**：名字能解析到函数表 → 一条 `Call`，`aux` 是全局下标。
    /// 2. **内建**：裸名命中 `Builtin` → 一条 `Call`，`aux` 是内建编码。
    /// 3. **动态**：其余（变量里装着的函数值、返回函数值的表达式）→ `CallDyn`。
    ///
    /// 第 3 种是"函数是一等公民"的代价，也是它的全部实现：`CallDyn` 多读一个槽，
    /// 其余与 `Call` 完全一样（同一个窗口、同一个压帧路径）。
    fn call(
        &mut self,
        dst: u8,
        callee: &Expr,
        args: &[Expr],
        span: Span,
    ) -> Result<(), CompileError> {
        if let ExprKind::Path(path) = &callee.kind {
            // `Msg::Move(1, 2)`：enum 元组变体的构造；`Ok(v)`：`Result` 的裸变体名。
            //
            // 必须在 `resolve` 之前拦 —— 走到 `resolve` 只会得到"未知函数"，
            // 而写对变体名的人最不需要这句话。
            let variant_hit = if let Some((en, v)) = split_variant(&path.segments) {
                self.types.enum_variant_info(&en, v).map(|(ti, tag, info)| {
                    (format!("{en}::{}", info.name), ti, tag, info.shape.clone())
                })
            } else if path.segments.len() == 1 {
                self.types
                    .result_variant(path.segments[0].as_str())
                    .map(|(ti, tag, info)| {
                        (
                            format!("Result::{}", info.name),
                            ti,
                            tag,
                            info.shape.clone(),
                        )
                    })
            } else {
                None
            };
            if let Some((q, ti, tag, shape)) = variant_hit {
                match &shape {
                    rua_analysis::VariantShape::Unit => {
                        return Err(CompileError::new(format!(
                            "`{q}` is an enum variant, not a function: write `{q}` without parentheses"
                        )));
                    }
                    rua_analysis::VariantShape::Struct(_) => {
                        return Err(CompileError::new(format!(
                            "variant `{q}` is a struct variant: construct it with `{q} {{ ... }}`"
                        )));
                    }
                    rua_analysis::VariantShape::Tuple(tys) => {
                        if tys.len() != args.len() {
                            return Err(CompileError::new(format!(
                                "variant `{q}` takes {} payload(s), got {}",
                                tys.len(),
                                args.len()
                            )));
                        }
                        self.variant_tuple(dst, ti, tag, args, span)?;
                        return Ok(());
                    }
                }
            }
            if let Some(idx) = self.index.resolve(path) {
                // 形参类型：只有**单段名**能查到（跨模块调用的签名不在本模块表里）
                let wants: Vec<Option<TyRef>> = if path.segments.len() == 1 {
                    match self.symbols.function(path.last()) {
                        Some(sig) => sig
                            .params
                            .iter()
                            .map(|p| p.ty.as_ref().map(|t| TyRef::resolve(t, self.aliases)))
                            .collect(),
                        None => Vec::new(),
                    }
                } else {
                    Vec::new()
                };
                // 静态可知的 `async fn` 才编 `CallAsync`（建协程、不执行体）。
                // 跨模块调用（多段名）的本模块签名表里没有，只能退回同步调用 ——
                // 那种调用仍会返回已完成的 Future，语义不错，只是不惰性。
                let is_async_callee = path.segments.len() == 1
                    && self
                        .symbols
                        .function(path.last())
                        .map_or(false, |s| s.is_async);
                // 实参按窗口连续摆放：dst+1, dst+2, ...
                for (i, a) in args.iter().enumerate() {
                    let from = self.static_ty_of(a);
                    let v = self.expr(a)?;
                    if let Some(w) = wants.get(i).and_then(|w| w.as_ref()) {
                        self.coerce_numeric(v, from.as_ref(), w, a.span)?;
                    }
                    debug_assert_eq!(v, self.next - 1);
                }
                let op = if is_async_callee {
                    Op::CallAsync
                } else {
                    Op::Call
                };
                self.emit(Instr::new(op, dst, args.len() as u8, 0, idx as u32), span);
                return Ok(());
            }
            // 宿主函数：编译期只知道名字和参数个数，实现挂在 `Vm` 上。
            // 排在 `resolve` 之后 —— 脚本自己定义了同名函数就以脚本为准，
            // 否则"注册一个宿主函数"会悄悄改掉已有程序的行为。
            //
            // 查表用**完整路径**拼出来的名字：宿主的关联函数声明成 `Vec2::new`，
            // 脚本写 `Vec2::new(..)` 才能命中。宿主是外来的，没有模块解析可言，
            // 字面量相等就是全部规则；单段名拼出来就是它自己，行为不变。
            let host_key = path.segments.join("::");
            if let Some(hi) = self.hosts.iter().position(|h| h.name == host_key) {
                let sig = &self.hosts[hi];
                if sig.arity != args.len() {
                    return Err(CompileError::new(format!(
                        "host function `{}` takes {} argument(s), got {}",
                        sig.name,
                        sig.arity,
                        args.len()
                    )));
                }
                for a in args {
                    let v = self.expr(a)?;
                    debug_assert_eq!(v, self.next - 1);
                }
                self.emit(call_host(dst, args.len() as u8, hi as u32), span);
                return Ok(());
            }
            // 内建只认裸名：`a::print` 这种写法没有意义
            let bare = (path.segments.len() == 1).then(|| path.last());
            if let Some(b) = bare.and_then(rua_bytecode::Builtin::by_name) {
                if b.arity() as usize != args.len() {
                    return Err(CompileError::new(format!(
                        "builtin `{}` takes {} argument(s)",
                        path.last(),
                        b.arity()
                    )));
                }
                // `print(x)` / `to_string(x)`：静态知道 x 的类型、且这个类型有带
                // self 的 `fmt`，就先调 `fmt`（ADR-009 / ADR-027）。
                //
                // 为什么在编译期特化而不是在 VM 里现查：内建函数是同步返回值的，
                // 要调脚本函数就得压帧，而主循环没法在内建里同步跑完一个帧。
                // 特化的代价是"动态类型（trait 对象）传进来的对象走默认格式"，
                // 这在半强类型的约定里可以接受 —— 标注了类型就按标注来。
                //
                // `to_string` 必须和 `print` 走同一条路：以前只有 `print` 特化，
                // 于是 `print(p)` 打印 `P!`、`to_string(p)` 返回 `<P#0>`，
                // 同一个对象两种文本，拼字符串和直接打印对不上。
                if matches!(
                    b,
                    rua_bytecode::Builtin::Print | rua_bytecode::Builtin::ToStr
                ) && args.len() == 1
                {
                    if let Some(fmt) = self.fmt_of_expr(&args[0]) {
                        let v = self.expr(&args[0])?;
                        // `Call dst, 1` 的参数窗口固定是 `dst+1`；`dst` 是刚分配的
                        // 返回值槽，所以 `dst+1` 是空闲临时区。
                        if v != dst + 1 {
                            self.emit(Instr::new(Op::Move, dst + 1, v, 0, 0), span);
                        }
                        self.emit(Instr::new(Op::Call, dst, 1, 0, fmt), span);
                        if b == rua_bytecode::Builtin::Print {
                            self.emit(Instr::new(Op::Move, dst + 1, dst, 0, 0), span);
                            self.emit(call_builtin(dst, 1, rua_bytecode::Builtin::Print), span);
                        }
                        return Ok(());
                    }
                    for a in args {
                        let v = self.expr(a)?;
                        debug_assert_eq!(v, self.next - 1);
                    }
                    self.emit(call_builtin(dst, 1, b), span);
                    return Ok(());
                }
                for a in args {
                    let v = self.expr(a)?;
                    debug_assert_eq!(v, self.next - 1);
                }
                self.emit(call_builtin(dst, args.len() as u8, b), span);
                return Ok(());
            }
            // 路径形式的内建：`reflect.name(x)` / `std::reflect::name(x)`。
            // 放在 `resolve` 之后，所以用户真有个 `reflect` 模块时不会被抢走 ——
            // 和 `print` 的优先级规则一致。
            if let Some(b) = rua_bytecode::Builtin::by_path(&path.segments) {
                if b.arity() as usize != args.len() {
                    return Err(CompileError::new(format!(
                        "builtin `{}` takes {} argument(s), got {}",
                        b.name(),
                        b.arity(),
                        args.len()
                    )));
                }
                for a in args {
                    let v = self.expr(a)?;
                    debug_assert_eq!(v, self.next - 1);
                }
                self.emit(call_builtin(dst, args.len() as u8, b), span);
                return Ok(());
            }
            // ADR-027：`reflect::implements` 已删除，它是 `any` 的第二条开锁通道。
            // 单独给提示而不是笼统的"未知函数"—— 这个名字用过的人一定是从旧文档抄的。
            if path.last() == "implements" {
                return Err(CompileError::new(
                    "`reflect::implements` was removed (ADR-027): test capabilities with a `match` type pattern; if it always holds, just write `v has Shape`",
                ));
            }
            if self.lookup(path.last()).is_some() {
                return self.call_dyn(dst, callee, args, span);
            }
            // `Option` 退役后的常见残留（ADR-025）：`Some(x)` 就是 `x` 本身
            if path.last() == "Some" {
                return Err(CompileError::new(
                    "there is no `Some`: it used to be the identity function, so write `x` instead of `Some(x)`. For something possibly empty, annotate the return type `T?`"
                        .to_string(),
                ));
            }
            return Err(CompileError::new(format!(
                "unknown function `{}` (check the spelling, whether `use` brings it in, and `pub`)",
                path.segments.join("::")
            )));
        }
        // 不是名字：先把被调值算出来（`arr[0](1)` / `f()(2)`）
        self.call_dyn(dst, callee, args, span)
    }

    /// 动态调用：先把被调值放到 `dst`，实参排 `dst+1..`，再一条 `CallDyn`。
    fn call_dyn(
        &mut self,
        dst: u8,
        callee: &Expr,
        args: &[Expr],
        span: Span,
    ) -> Result<(), CompileError> {
        let f = self.expr(callee)?;
        if f != dst {
            self.emit(Instr::three(Op::Move, dst, f, 0), span);
            // 被调值已经搬走，中间那些临时槽全部作废，实参才能从 dst+1 连续排起
            self.free_to(dst + 1);
        }
        for a in args {
            let v = self.expr(a)?;
            debug_assert_eq!(v, self.next - 1);
        }
        self.emit(Instr::new(Op::CallDyn, dst, args.len() as u8, dst, 0), span);
        Ok(())
    }

    // ------------------------------------------------------------ 对象

    /// `Circle { r: 2.0 }` → `NewObject` + 每个字段一条 `InitField`。
    ///
    /// 字段顺序跟着源码写，不跟 descriptor —— 所以对象创建完之前不会有人读它，
    /// 顺序自由。缺字段 / 多字段都在编译期报，不留到运行期。
    /// 类型名 → 限定名（`geo::a::Point`）。
    ///
    /// 与 analysis 的 `qualify` 同一套规则：从当前函数的命名前缀由内向外试，
    /// 命中类型表就用那一层。`mod` 展平后源码里的 `Point` 靠这一步找回 `a::`。
    fn qualify_type_name(&self, name: &str) -> String {
        if name.contains("::") {
            return name.to_string();
        }
        let mut scopes: Vec<String> = vec![String::new()];
        if let Some((prefix, _)) = self.fn_name.rsplit_once("::") {
            let segs: Vec<&str> = prefix.split("::").collect();
            for i in 1..=segs.len() {
                scopes.push(segs[..i].join("::"));
            }
        }
        for s in scopes.iter().rev() {
            let cand = if s.is_empty() {
                name.to_string()
            } else {
                format!("{s}::{name}")
            };
            if self.types.by_name(&cand).is_some() {
                return cand;
            }
        }
        // `use geo1::Vec2 as V1;` 之后写 `V1`：别名 → 原模块的全名
        for imp in &self.symbols.imports {
            for (local, orig) in &imp.names {
                if local != name {
                    continue;
                }
                let m = imp.module.join("::");
                let full = if m.is_empty() {
                    orig.clone()
                } else {
                    format!("{m}::{orig}")
                };
                if self.types.by_name(&full).is_some() {
                    return full;
                }
            }
        }
        name.to_string()
    }

    /// `column<P>` 里的 `P` 在类型表里的下标。
    ///
    /// 只认具名 struct：列的形状是"每行有同一组字段、按同一顺序"，只有 struct
    /// 的 descriptor 能给出这组字段。句柄（对象在宿主那边）、enum（字段集合随
    /// 变体而变）都建不出列，写进标注就当场报错，别留到运行期。
    fn column_type_index(&self, inner: &rua_analysis::Ty) -> Result<usize, CompileError> {
        let rua_analysis::Ty::Named(n) = inner else {
            return Err(CompileError::new(format!(
                "`column<{}>`: a column needs a struct row type",
                inner.display()
            )));
        };
        let full = self.qualify_type_name(n);
        let Some(ti) = self.types.by_name(&full) else {
            return Err(CompileError::new(format!(
                "`column<{n}>`: unknown struct `{n}`"
            )));
        };
        if self.types.descs[ti].kind != rua_core::descriptor::TypeKind::Struct {
            return Err(CompileError::new(format!(
                "`column<{n}>`: only a struct has columns to store"
            )));
        }
        Ok(ti)
    }

    /// `Counter { n: 5 }`：句柄字面量 = 一次宿主工厂调用。
    ///
    /// 句柄没有字段布局（对象在宿主那边），所以这里只能按构造器签名把**具名**
    /// 实参重排成**位置**实参，再发一条 `CallHost`。名字到位置的映射在编译期
    /// 就消失了 —— 生成的代码与手写 `Counter::new(5)` 逐字节相同。
    fn handle_lit(
        &mut self,
        dst: u8,
        path: &Path,
        fields: &[rua_syntax::ast::FieldInit],
        full: &str,
        span: Span,
    ) -> Result<(), CompileError> {
        let short = full.rsplit("::").next().unwrap_or(full);
        let ctor = self
            .handle_ctors
            .get(full)
            .or_else(|| self.handle_ctors.get(short))
            .ok_or_else(|| {
                CompileError::new(format!(
                    "handle `{}` has no constructor: add `fn new(...) -> Self` to its `#[rua::handle] impl`, or use a host function that returns it",
                    path.display()
                ))
            })?;
        let params = ctor.params.clone();
        let factory = ctor.factory.clone();

        // 具名实参 → 位置实参。拼错、重复、缺一个，都当场报。
        let mut ordered: Vec<Option<&Expr>> = vec![None; params.len()];
        for f in fields {
            let Some(i) = params.iter().position(|p| *p == f.name) else {
                return Err(CompileError::new(format!(
                    "`{}` has no constructor parameter `{}` (it takes: {})",
                    path.display(),
                    f.name,
                    params.join(", ")
                )));
            };
            if ordered[i].is_some() {
                return Err(CompileError::new(format!(
                    "constructor parameter `{}` of `{}` given twice",
                    f.name,
                    path.display()
                )));
            }
            ordered[i] = Some(&f.value);
        }
        let missing: Vec<&str> = params
            .iter()
            .zip(&ordered)
            .filter(|(_, v)| v.is_none())
            .map(|(p, _)| p.as_str())
            .collect();
        if !missing.is_empty() {
            return Err(CompileError::new(format!(
                "`{}` is missing constructor parameter(s): {}",
                path.display(),
                missing.join(", ")
            )));
        }

        let Some(hi) = self.hosts.iter().position(|h| h.name == factory) else {
            return Err(CompileError::new(format!(
                "handle constructor `{factory}` is not declared as a host function (pass it to `Compiler::with_host`)"
            )));
        };
        if self.hosts[hi].arity != params.len() {
            return Err(CompileError::new(format!(
                "host function `{factory}` takes {} argument(s), but the constructor declares {}",
                self.hosts[hi].arity,
                params.len()
            )));
        }
        for slot in &ordered {
            let v = self.expr(slot.expect("checked above"))?;
            debug_assert_eq!(v, self.next - 1);
        }
        self.emit(call_host(dst, params.len() as u8, hi as u32), span);
        // 构造出来就是一个句柄，静态类型就是它自己。
        self.expr_tys
            .insert(dst, rua_analysis::Ty::Named(full.to_string()));
        Ok(())
    }

    fn struct_lit(
        &mut self,
        dst: u8,
        path: &Path,
        fields: &[rua_syntax::ast::FieldInit],
        span: Span,
    ) -> Result<(), CompileError> {
        // `Msg::Move { x: 1 }`：enum 的结构变体。
        //
        // 放在"把路径当类型名"之前：`qualify_type_name("Msg::Move")` 只会得到
        // 一个不存在的类型，报「未知类型 `Msg::Move`」—— 但用户写的是对的。
        if let Some((en, v)) = split_variant(&path.segments) {
            let hit = self
                .types
                .enum_variant_info(&en, v)
                .map(|(ti, tag, info)| (ti, tag, info.name.clone(), info.shape.clone()));
            if let Some((ti, tag, vname, shape)) = hit {
                let q = format!("{en}::{vname}");
                if !matches!(shape, rua_analysis::VariantShape::Struct(_)) {
                    return Err(CompileError::new(format!(
                        "variant `{q}` is not a struct variant: construct it with a positional payload"
                    )));
                }
                return self.variant_struct(dst, ti, tag, &vname, fields, span);
            }
        }
        // 限定名：`mod a` 里写 `Point` 要落到 `a::Point`，不能靠末段名撞
        let full = self.qualify_type_name(&path.segments.join("::"));
        let ti = self.types.by_name(&full).ok_or_else(|| {
            CompileError::new(format!(
                "unknown type `{}` (is it a struct? is the spelling right?)",
                path.display()
            ))
        })?;
        let desc = self.types.descs[ti];

        // 句柄：对象在宿主那边，`Counter { n: 5 }` 只能编成一次工厂调用。
        if desc.kind == rua_core::descriptor::TypeKind::Handle {
            return self.handle_lit(dst, path, fields, &full, span);
        }

        self.emit(Instr::unary(Op::NewObject, dst, ti as u32), span);
        self.expr_tys.insert(dst, rua_analysis::Ty::Named(full));

        for f in fields {
            let known = desc
                .fields
                .iter()
                .any(|d| self.names.name_of(d.name) == Some(f.name.as_str()));
            if !known {
                let have: Vec<&str> = desc
                    .fields
                    .iter()
                    .filter_map(|d| self.names.name_of(d.name))
                    .collect();
                return Err(CompileError::new(format!(
                    "`{}` has no field `{}` (it has: {})",
                    path.last(),
                    f.name,
                    have.join(", ")
                )));
            }
            let v = self.expr(&f.value)?;
            let sid = self.symbol(&f.name)?;
            self.emit(Instr::new(Op::InitField, dst, v, 0, sid.0), f.span);
        }

        let missing: Vec<&str> = desc
            .fields
            .iter()
            .filter_map(|d| self.names.name_of(d.name))
            .filter(|n| !fields.iter().any(|f| f.name == *n))
            .collect();
        if !missing.is_empty() {
            return Err(CompileError::new(format!(
                "`{}` is missing field {}",
                path.last(),
                missing.join(", ")
            )));
        }
        Ok(())
    }

    /// `Suit::Hearts` → `(类型下标, tag)`。不是 enum 变体就 `None`。
    ///
    /// 末段是变体，前面所有段是 enum 名：`a::Suit::Hearts`、`std::result::Result::Ok`
    /// 都能落到这里。enum 名用 `.` 连接去查 `Types` 的表，拼不到再退末段。
    fn enum_variant_of_path(&self, p: &Path) -> Option<(usize, u32)> {
        // 单段只认 `Result` 的变体：`Ok` / `Err` 是 prelude 里的裸名，
        // `match r { Ok(v) => .. }` 不用写 `Result::`。
        if p.segments.len() == 1 {
            return self
                .types
                .result_variant(p.segments[0].as_str())
                .map(|(ti, tag, _)| (ti, tag));
        }
        let (en, v) = split_variant(&p.segments)?;
        self.types.enum_variant_of(&en, v).or_else(|| {
            let short = en.rsplit("::").next().unwrap_or(&en);
            self.types.enum_variant_of(short, v)
        })
    }

    /// enum 值构造的第一半：建对象。
    ///
    /// `$tag` 留到最后写 —— 中途 GC 扫到一个还没有 tag 的对象不构成问题，
    /// 对象在这段时间里没有逃逸（槽只被本函数写，`expr` 期间不会触发安全点）。
    fn enum_new(&mut self, dst: u8, ti: usize, span: Span) -> Result<(), CompileError> {
        self.emit(Instr::unary(Op::NewObject, dst, ti as u32), span);
        Ok(())
    }

    /// enum 值构造的最后一半：写 `$tag`，把静态类型登记到 `dst`。
    fn enum_tag(&mut self, dst: u8, ti: usize, tag: u32, span: Span) -> Result<(), CompileError> {
        let k = self.alloc()?;
        self.load_const(k, Const::Int(tag as i64), span);
        let sid = self.symbol("$tag")?;
        self.emit(Instr::new(Op::InitField, dst, k, 0, sid.0), span);
        let full = self
            .names
            .name_of(self.types.descs[ti].name)
            .unwrap_or("<enum>")
            .to_string();
        self.expr_tys.insert(dst, rua_analysis::Ty::Named(full));
        Ok(())
    }

    /// 单元变体的构造：`Object { desc: T, $tag: k }`。
    ///
    /// 零新操作码 —— `NewObject` + `InitField` 都是既有指令，`struct` 字面量
    /// 走的就是这条。
    fn variant_unit(
        &mut self,
        dst: u8,
        ti: usize,
        tag: u32,
        span: Span,
    ) -> Result<(), CompileError> {
        self.enum_new(dst, ti, span)?;
        self.enum_tag(dst, ti, tag, span)
    }

    /// 元组变体的构造：`Msg::Move(1, 2)` → `$0 = 1, $1 = 2, $tag = k`。
    ///
    /// 与 `struct_lit` 一样逐个求值、逐个 `InitField`，不预分配载荷槽：
    /// `InitField` 的 `b` 只要求"装值的槽"，不要求紧邻对象。
    fn variant_tuple(
        &mut self,
        dst: u8,
        ti: usize,
        tag: u32,
        args: &[Expr],
        span: Span,
    ) -> Result<(), CompileError> {
        self.enum_new(dst, ti, span)?;
        for (i, a) in args.iter().enumerate() {
            let v = self.expr(a)?;
            let sid = self.symbol(&format!("${i}"))?;
            self.emit(Instr::new(Op::InitField, dst, v, 0, sid.0), a.span);
        }
        self.enum_tag(dst, ti, tag, span)
    }

    /// 结构变体的构造：`Msg::Move { x: 1 }` → `x = 1, $tag = k`。
    ///
    /// 字段校验与分析层重复了一遍。这不是冗余洁癖：`emit` 拿不到分析阶段的
    /// 诊断，一个不在 descriptor 里的字段名会让 `symbol()` 报"编译器内部错误"，
    /// 而这其实是用户写错了名字。
    fn variant_struct(
        &mut self,
        dst: u8,
        ti: usize,
        tag: u32,
        vname: &str,
        fields: &[rua_syntax::ast::FieldInit],
        span: Span,
    ) -> Result<(), CompileError> {
        let desc = self.types.descs[ti];
        self.enum_new(dst, ti, span)?;
        for f in fields {
            let known = desc
                .fields
                .iter()
                .any(|d| self.names.name_of(d.name) == Some(f.name.as_str()));
            if !known {
                let have: Vec<&str> = desc
                    .fields
                    .iter()
                    .filter_map(|d| self.names.name_of(d.name))
                    .filter(|n| *n != "$tag")
                    .collect();
                let short = desc.name;
                let ename = self
                    .names
                    .name_of(short)
                    .map(|n| n.rsplit("::").next().unwrap_or(n))
                    .unwrap_or("<enum>");
                return Err(CompileError::new(format!(
                    "variant `{ename}::{vname}` has no field `{}` (it has: {})",
                    f.name,
                    have.join(", ")
                )));
            }
            let v = self.expr(&f.value)?;
            let sid = self.symbol(&f.name)?;
            self.emit(Instr::new(Op::InitField, dst, v, 0, sid.0), f.span);
        }
        self.enum_tag(dst, ti, tag, span)
    }

    /// `c.area()` → 两条路：
    ///
    /// * 接收者推导出具体 struct → 一条 `Call`，编译期就把函数定死；
    /// * 推不出来（`array` 元素、`impl Trait` 参数、动态值）→ 一条 `CallMethodDyn`，
    ///   运行期拿接收者的 descriptor 按名字查方法。
    ///
    /// 平凡路径永远是前者：脚本里绝大多数方法调用的接收者类型编译期就定，
    /// 每个调用都过 vtbl 等于白扔单态化的机会。
    /// 宿主有没有在 `ty` 上挂 `name` 这个方法（`#[rua::impls]` / `method = "…"`）。
    ///
    /// 只有它能让"静态类型是具名 struct、descriptor 里却没有这个方法"
    /// 从编译错误降级成动态分派。
    fn is_host_method(&self, ty: &str, name: &str) -> bool {
        self.type_methods
            .iter()
            .any(|(t, n)| *t == ty && *n == name)
    }

    fn method_call(
        &mut self,
        dst: u8,
        recv: &Expr,
        name: &str,
        args: &[Expr],
        span: Span,
    ) -> Result<(), CompileError> {
        // 接收者落在 `dst+1`：它就是 arg0。`dst` 本身留给返回值槽，
        // 后面的实参自然排在 `dst+2..`（调用窗口约定，§8.3）。
        // 快速路径：`xs.push(v)`，`xs` 是已绑定且类型已知为 array 的变量。
        // 连接收者那一份 `Move` 都省掉 —— 一行就是一条 `ArrayPush`。
        if name == "push" && args.len() == 1 && self.discard {
            if let ExprKind::Path(p) = &recv.kind {
                if p.segments.len() == 1 {
                    if let Some(slot) = self.lookup(p.last()) {
                        // `array` 与 `array<T>` 都是数组。只认 `Ty::Array` 的话，
                        // 写了 `let xs: array<int> = []` 反而掉进动态方法分派 ——
                        // 标注元素类型本该让代码更快，不能反过来更慢。
                        if matches!(
                            self.slot_ty(slot),
                            Some(rua_analysis::Ty::Array) | Some(rua_analysis::Ty::ArrayOf(_))
                        ) {
                            let v = if pure_operand(&args[0]) {
                                self.operand(&args[0])?
                            } else {
                                self.expr(&args[0])?
                            };
                            self.emit(Instr::three(Op::ArrayPush, slot, v, 0), span);
                            return Ok(());
                        }
                    }
                }
            }
        }

        let r = self.expr(recv)?;
        debug_assert_eq!(r, dst + 1);

        // 静态已知接收者是 array 时，`len` / `push` 直接落到专有指令：
        // 省掉接收者与实参的两次 `Move`，也省掉运行期按名字查表。
        // `push` 只在值没人要时才这么做 —— `ArrayPush` 不写返回值。
        if matches!(
            self.slot_ty(r),
            Some(rua_analysis::Ty::Array) | Some(rua_analysis::Ty::ArrayOf(_))
        ) {
            if name == "len" && args.is_empty() {
                self.emit(Instr::three(Op::ArrayLen, dst, r, 0), span);
                return Ok(());
            }
            if name == "push" && args.len() == 1 && self.discard {
                let v = if pure_operand(&args[0]) {
                    self.operand(&args[0])?
                } else {
                    self.expr(&args[0])?
                };
                self.emit(Instr::three(Op::ArrayPush, r, v, 0), span);
                return Ok(());
            }
        }

        for a in args {
            let v = self.expr(a)?;
            debug_assert_eq!(v, self.next - 1);
        }

        // 接收者的类型先看槽，再看表达式本身：`"abc".nope()` 的接收者从来
        // 没进过 `expr_tys`，只有 `static_ty_of` 认得出它是 `string`。
        let ty = self.slot_ty(r).or_else(|| self.static_ty_of(recv));
        self.check_not_none(r, recv, span);
        // 接收者静态类型是内建类型时，"方法名不在符号表"就是"这个类型没有
        // 这个方法"。不这么说的话，写错 `"abc".nopes()` 会看到一句讲
        // 符号表预登记的内部提示。
        let builtin_ty = match &ty {
            Some(rua_analysis::Ty::Str) => Some("string"),
            Some(rua_analysis::Ty::Array | rua_analysis::Ty::ArrayOf(_)) => Some("array"),
            Some(rua_analysis::Ty::Dict | rua_analysis::Ty::DictOf(_, _)) => Some("dict"),
            // `int` 上的方法（ADR-043）。`number` 不给：它可能是 int 也可能
            // 是 float，而 int 方法和 float 方法不是同一批，静态定不下来。
            Some(rua_analysis::Ty::Int) => Some("int"),
            Some(rua_analysis::Ty::Float) => Some("float"),
            _ => None,
        };
        let Some(rua_analysis::Ty::Named(type_name)) = ty else {
            // 动态分派：方法名进 `aux`，接收者的 descriptor 在运行期决定。
            //
            // 方法名可能在符号表里（impl 里的方法），也可能是内建方法
            // （`xs.push`、`"a".split`）—— 后者已经在 `compile_graph` 里预登记过。
            let sid = self.names.get(name).ok_or_else(|| match builtin_ty {
                Some(t) => CompileError::new(format!("`{t}` has no method `{name}`")),
                None => CompileError::new(format!(
                    "method name `{name}` is missing from the symbol table (adding a builtin method also means updating the pre-registration table in `compile_graph`)"
                )),
            })?;
            self.emit(
                Instr::new(Op::CallMethodDyn, dst, args.len() as u8 + 1, 0, sid.0),
                span,
            );
            return Ok(());
        };

        let short = type_name
            .rsplit("::")
            .next()
            .unwrap_or(&type_name)
            .to_string();
        let ti = self
            .types
            .by_name(&type_name)
            .or_else(|| self.types.by_name(&short));
        let Some(ti) = ti else {
            // 类型名不是 struct —— 可能是 trait 名（`f: Fn1`），也可能是纯注解。
            // 半强类型的约定是"静态解析不到就退到运行期"，**不是报错**：
            // trait 对象的方法调用本来就该按 descriptor 现查（ADR-004 的 CallMethodDyn）。
            let sid = self
                .names
                .get(name)
                .ok_or_else(|| CompileError::new(format!("method name `{name}` is missing from the symbol table")))?;
            self.emit(
                Instr::new(Op::CallMethodDyn, dst, args.len() as u8 + 1, 0, sid.0),
                span,
            );
            return Ok(());
        };
        let desc = self.types.descs[ti];
        let m = match desc
            .methods
            .iter()
            .find(|m| self.names.name_of(m.name) == Some(name))
        {
            Some(m) => m,
            None if self.is_host_method(&type_name, name) || self.is_host_method(&short, name) => {
                // 宿主挂在类型上的方法（`#[rua::impls]`）：descriptor 里没有，
                // 运行期由 `Vm` 的 `type_methods` 接住。名字已经 intern 过。
                let sid = self
                    .names
                    .get(name)
                    .ok_or_else(|| CompileError::new(format!("method name `{name}` is missing from the symbol table")))?;
                self.emit(
                    Instr::new(Op::CallMethodDyn, dst, args.len() as u8 + 1, 0, sid.0),
                    span,
                );
                return Ok(());
            }
            None => {
                return Err(CompileError::new(format!(
                    "`{short}` has no method `{name}` (missing from the impl?)"
                )));
            }
        };
        if !m.has_self {
            return Err(CompileError::new(format!(
                "`{short}::{name}` is an associated function (no `self`) and cannot be called as a method: write `{short}::{name}(...)`"
            )));
        }

        self.emit(
            Instr::new(Op::Call, dst, args.len() as u8 + 1, 0, m.func.0),
            span,
        );
        Ok(())
    }

    // ------------------------------------------------------------ match

    fn match_expr(
        &mut self,
        scrutinee: &Expr,
        arms: &[MatchArm],
        dst: u8,
        span: Span,
    ) -> Result<(), CompileError> {
        let s = self.expr(scrutinee)?;
        let mut ends: Vec<usize> = Vec::new();
        let mut has_default = false;

        for arm in arms {
            let mut misses: Vec<usize> = Vec::new();
            self.pat_test(&arm.pattern, s, &mut misses)?;
            if let Some(g) = &arm.guard {
                let c = self.operand(g)?;
                misses.push(self.jump(Op::JumpIfNot, c, g.span));
            }

            let v = self.expr(&arm.body)?;
            self.emit(Instr::three(Op::Move, dst, v, 0), arm.body.span);
            ends.push(self.jump(Op::Jump, 0, arm.span));

            for at in misses {
                self.patch(at);
            }
            if arm.guard.is_none()
                && matches!(
                    arm.pattern.kind,
                    PatternKind::Wild | PatternKind::Binding(_)
                )
            {
                has_default = true;
                break;
            }
        }

        if !has_default {
            self.emit(Instr::unary(Op::LoadNone, dst, 0), span);
        }
        for at in ends {
            self.patch(at);
        }
        Ok(())
    }

    /// 类型模式的目标 id（ADR-027）：`Named` 查 descriptor，其余用内建编号。
    fn pattern_type_id(&mut self, ty: &rua_analysis::Ty, _span: Span) -> Result<u32, CompileError> {
        Ok(match ty {
            rua_analysis::Ty::Named(n) => {
                let short = n.rsplit("::").next().unwrap_or(n);
                match self.types.by_name(n).or_else(|| self.types.by_name(short)) {
                    Some(i) => self.types.descs[i].type_id.0,
                    None => {
                        return Err(CompileError::new(format!(
                            "type `{n}` in the pattern is undefined (is it a struct? is the spelling right?)"
                        )));
                    }
                }
            }
            t => t.type_id(),
        })
    }

    /// 判"这是 enum 的哪个变体"：先 `IsType` 比类型，再读 `$tag` 比编号。
    ///
    /// 两步都必要：`$tag` 只有类型对了才有意义（别的对象也有 `$tag` 字段，
    /// 只是值不同）；而类型对了也必须再比 tag，否则一个 enum 的任一变体都会
    /// 命中每个分支。
    fn enum_tag_miss(
        &mut self,
        s: u8,
        ti: usize,
        tag: u32,
        sp: Span,
        misses: &mut Vec<usize>,
    ) -> Result<(), CompileError> {
        let tid = self.types.descs[ti].type_id.0;
        let ok = self.alloc()?;
        self.emit(Instr::new(Op::IsType, ok, s, 0, tid), sp);
        misses.push(self.jump(Op::JumpIfNot, ok, sp));

        let sid = self.symbol("$tag")?;
        let g = self.alloc()?;
        self.emit(Instr::new(Op::GetFieldDyn, g, s, 0, sid.0), sp);
        let c = self.alloc()?;
        self.load_const(c, Const::Int(tag as i64), sp);
        self.emit_eq_miss(g, c, sp, misses)
    }

    /// 读一个字段到新槽。`GetFieldDyn` 按名字查，缺字段运行期给 `None`。
    fn field_of(&mut self, s: u8, name: &str, sp: Span) -> Result<u8, CompileError> {
        let sid = self.symbol(name)?;
        let fv = self.alloc()?;
        self.emit(Instr::new(Op::GetFieldDyn, fv, s, 0, sid.0), sp);
        Ok(fv)
    }

    /// 一个模式的"测试 + 绑定"。**不命中时把跳转追加到 `misses`**，命中则顺序往下走。
    ///
    /// 之所以不在这里 patch：`A | B` 需要"某个分支命中就跳过其余分支"，
    /// 只有调用方（`match_expr` / `Or` 本身）知道失败跳转该落到哪。
    fn pat_test(
        &mut self,
        p: &Pattern,
        s: u8,
        misses: &mut Vec<usize>,
    ) -> Result<(), CompileError> {
        let sp = p.span;
        match &p.kind {
            PatternKind::Wild => Ok(()),

            PatternKind::Binding(name) => {
                let slot = self.alloc()?;
                self.emit(Instr::three(Op::Move, slot, s, 0), sp);
                self.bind(name.clone(), slot);
                self.slot_types
                    .push((slot, name.clone(), TyRef::new(rua_analysis::Ty::Dynamic)));
                Ok(())
            }

            PatternKind::Int(v) => {
                let c = self.alloc()?;
                self.load_const(c, Const::Int(*v), sp);
                self.emit_eq_miss(s, c, sp, misses)
            }
            PatternKind::Float(v) => {
                let c = self.alloc()?;
                self.load_const(c, Const::Float(*v), sp);
                self.emit_eq_miss(s, c, sp, misses)
            }
            PatternKind::Lit(Lit::Bool(b)) => {
                let c = self.alloc()?;
                self.emit(Instr::new(Op::LoadBool, c, *b as u8, 0, 0), sp);
                self.emit_eq_miss(s, c, sp, misses)
            }
            PatternKind::Lit(Lit::None) => {
                let c = self.alloc()?;
                self.emit(Instr::unary(Op::LoadNone, c, 0), sp);
                self.emit_eq_miss(s, c, sp, misses)
            }
            PatternKind::Str(text) => {
                let c = self.alloc()?;
                let idx = self
                    .consts
                    .intern_str(single_text(text).as_deref().unwrap_or(""));
                self.load_const(c, Const::Str(idx), sp);
                self.emit_eq_miss(s, c, sp, misses)
            }

            // 大写名字：struct 的类型模式，或 enum 的单元变体
            PatternKind::Path(path) => {
                // `MAX_HP => ...`：常量模式等价于把常量值当字面量模式比较。
                if let Some(value) = self
                    .types_table
                    .and_then(|t| t.const_value(sp))
                    .cloned()
                {
                    let c = self.alloc()?;
                    match value {
                        rua_analysis::ConstValue::None => {
                            self.emit(Instr::unary(Op::LoadNone, c, 0), sp);
                        }
                        rua_analysis::ConstValue::Bool(b) => {
                            self.emit(Instr::new(Op::LoadBool, c, b as u8, 0, 0), sp);
                        }
                        rua_analysis::ConstValue::Int(v) => {
                            self.load_const(c, Const::Int(v), sp);
                        }
                        rua_analysis::ConstValue::Float(v) => {
                            self.load_const(c, Const::Float(v), sp);
                        }
                        rua_analysis::ConstValue::Str(s) => {
                            let idx = self.consts.intern_str(&s);
                            self.load_const(c, Const::Str(idx), sp);
                        }
                    }
                    return self.emit_eq_miss(s, c, sp, misses);
                }
                // `Msg::Quit`：判 tag，不判"是不是这个类型" —— 整个 enum 的
                // 类型是 `IsType` 能判的，但这里要的是"哪个变体"。
                if let Some((ti, tag)) = self.enum_variant_of_path(path) {
                    return self.enum_tag_miss(s, ti, tag, sp, misses);
                }
                let name = path.segments.join("::");
                let tid = self.pattern_type_id(&rua_analysis::Ty::Named(name), sp)?;
                let ok = self.alloc()?;
                self.emit(Instr::new(Op::IsType, ok, s, 0, tid), sp);
                misses.push(self.jump(Op::JumpIfNot, ok, sp));
                Ok(())
            }

            // `Msg::Move(a, b)`：判 tag，再按位置把载荷绑到子模式。
            //
            // 载荷用 `GetFieldDyn("$0")` 读 —— descriptor 的字段区是按名字
            // 去重的并集，`$0` 在任何一个元组变体里都指第一个载荷。
            PatternKind::Variant { path, items } => {
                let q = path.segments.join("::");
                let Some((ti, tag)) = self.enum_variant_of_path(path) else {
                    return Err(CompileError::new(format!(
                        "`{q}` is not an enum variant (write `Enum::Variant(...)`)"
                    )));
                };
                self.enum_tag_miss(s, ti, tag, sp, misses)?;
                for (i, sub) in items.iter().enumerate() {
                    let fv = self.field_of(s, &format!("${i}"), sub.span)?;
                    self.pat_test(sub, fv, misses)?;
                }
                Ok(())
            }

            // 类型模式（ADR-027）：`int` / `Sq` / `dyn Shape`
            PatternKind::Type(r) => {
                if r.is_dyn {
                    // 和 `has` 同一条路：`call_builtin Implements(值, trait 名)`，
                    // 不加新操作码（主循环体积是性能项）
                    let short = r.name.rsplit("::").next().unwrap_or(&r.name);
                    let sid = self.consts.intern_str(short);
                    let base = self.alloc()?;
                    let a0 = self.alloc()?;
                    let a1 = self.alloc()?;
                    if s != a0 {
                        self.emit(Instr::new(Op::Move, a0, s, 0, 0), sp);
                    }
                    self.load_const(a1, Const::Str(sid), sp);
                    self.emit(call_builtin(base, 2, rua_bytecode::Builtin::Implements), sp);
                    misses.push(self.jump(Op::JumpIfNot, base, sp));
                } else {
                    let ty = rua_analysis::Ty::from_name(&r.name);
                    let tid = self.pattern_type_id(&ty, sp)?;
                    let ok = self.alloc()?;
                    self.emit(Instr::new(Op::IsType, ok, s, 0, tid), sp);
                    misses.push(self.jump(Op::JumpIfNot, ok, sp));
                }
                Ok(())
            }

            PatternKind::Or(alts) => {
                if alts.iter().any(pat_has_binding) {
                    return Err(CompileError::new(
                        "an `A | B` pattern cannot bind variables: the arms bind different names, so the slot holds garbage",
                    ));
                }
                let mut oks: Vec<usize> = Vec::new();
                let last = alts.len().saturating_sub(1);
                for (i, alt) in alts.iter().enumerate() {
                    let mut local: Vec<usize> = Vec::new();
                    self.pat_test(alt, s, &mut local)?;
                    if i < last {
                        // 命中 → 跳过后面所有分支
                        oks.push(self.jump(Op::Jump, 0, sp));
                        for at in local {
                            self.patch(at);
                        }
                    } else {
                        misses.extend(local);
                    }
                }
                for at in oks {
                    self.patch(at);
                }
                Ok(())
            }

            PatternKind::Struct { path, fields, .. } => {
                // `Msg::Point { x, y }`：enum 的结构变体。
                //
                // 和下面 struct 解构的区别只有一处：先判 tag。字段读取完全
                // 一样，因为 enum 的字段区就是按名字查的。
                let hit = self.enum_variant_of_path(path);
                if let Some((ti, tag)) = hit {
                    // 进来时 `segments.len() >= 2`（否则 `hit` 是 None）
                    let en = path.segments[..path.segments.len() - 1].join("::");
                    let desc = self.types.descs[ti];
                    for f in fields {
                        if !desc
                            .fields
                            .iter()
                            .any(|d| self.names.name_of(d.name) == Some(f.name.as_str()))
                        {
                            return Err(CompileError::new(format!(
                                "enum `{en}` has no field `{}`",
                                f.name
                            )));
                        }
                    }
                    self.enum_tag_miss(s, ti, tag, sp, misses)?;
                    for f in fields {
                        let fv = self.field_of(s, &f.name, f.span)?;
                        match &f.pat {
                            None => {
                                let slot = self.alloc()?;
                                self.emit(Instr::three(Op::Move, slot, fv, 0), f.span);
                                self.bind(f.name.clone(), slot);
                                self.slot_types.push((
                                    slot,
                                    f.name.clone(),
                                    TyRef::new(rua_analysis::Ty::Dynamic),
                                ));
                            }
                            Some(sub) => self.pat_test(sub, fv, misses)?,
                        }
                    }
                    return Ok(());
                }
                let name = path.display();
                let short = name.rsplit("::").next().unwrap_or(&name).to_string();
                let ti = self
                    .types
                    .by_name(&name)
                    .or_else(|| self.types.by_name(&short))
                    .ok_or_else(|| {
                        CompileError::new(format!("`{name}` in the destructuring pattern is not a known type"))
                    })?;
                let desc = self.types.descs[ti];

                // 字段名写错要在编译期报，不能等 `GetFieldDyn` 在运行期炸
                for f in fields {
                    if !desc
                        .fields
                        .iter()
                        .any(|d| self.names.name_of(d.name) == Some(f.name.as_str()))
                    {
                        return Err(CompileError::new(format!(
                            "type `{short}` has no field `{}`",
                            f.name
                        )));
                    }
                }

                let t = self.alloc()?;
                self.emit(Instr::new(Op::IsType, t, s, 0, desc.type_id.0), sp);
                misses.push(self.jump(Op::JumpIfNot, t, sp));

                for f in fields {
                    let sid = self.symbol(&f.name)?;
                    let fv = self.alloc()?;
                    self.emit(Instr::new(Op::GetFieldDyn, fv, s, 0, sid.0), f.span);
                    match &f.pat {
                        // 简写 `{ x }` 就是 `x: x`
                        None => {
                            let slot = self.alloc()?;
                            self.emit(Instr::three(Op::Move, slot, fv, 0), f.span);
                            self.bind(f.name.clone(), slot);
                            self.slot_types.push((
                                slot,
                                f.name.clone(),
                                TyRef::new(rua_analysis::Ty::Dynamic),
                            ));
                        }
                        Some(sub) => self.pat_test(sub, fv, misses)?,
                    }
                }
                Ok(())
            }
        }
    }

    /// `Eq` 之后跟一条"不等就跳"。
    fn emit_eq_miss(
        &mut self,
        s: u8,
        c: u8,
        sp: Span,
        misses: &mut Vec<usize>,
    ) -> Result<(), CompileError> {
        let t = self.alloc()?;
        self.emit(Instr::three(Op::Eq, t, s, c), sp);
        misses.push(self.jump(Op::JumpIfNot, t, sp));
        Ok(())
    }

    // ------------------------------------------------------------ 字符串插值

    fn interp(
        &mut self,
        s: &rua_syntax::lexer::StrLit,
        dst: u8,
        span: Span,
    ) -> Result<(), CompileError> {
        // `StrLit` 里存的是源码片段；插值表达式由 parser 展开过时走 `Interp`
        let text = single_text(s).unwrap_or_default();
        let idx = self.consts.intern_str(&text);
        self.load_const(dst, Const::Str(idx), span);
        Ok(())
    }

    /// 把一段插值求值成字符串：有 `Display::fmt` 就先调它。
    ///
    /// `print` / `to_string` 已经在调用点做了同样的特化（ADR-009），插值这里
    /// 不跟上就会出现 `to_string(p)` 是 `P!`、`"${p}"` 是 `<P#0>` —— 同一个
    /// 对象三种文本。`fmt` 的返回值已是字符串，末尾的 `ToString` 对它是恒等。
    fn interp_piece_str(&mut self, e: &Expr, dst: u8, sp: Span) -> Result<(), CompileError> {
        let fmt = self.fmt_of_expr(e);
        // 有 `fmt` 时必须走 `expr`（复制到新槽）：`Call` 的窗口要求返回值与
        // 接收者相邻，而 `operand` 返回的可能是变量自己的槽，`+1` 不受控。
        let s = match fmt {
            Some(_) => self.expr(e)?,
            None if pure_operand(e) => self.operand(e)?,
            None => self.expr(e)?,
        };
        if let Some(fmt) = fmt {
            let recv = self.alloc()?;
            debug_assert_eq!(recv, s + 1, "the `fmt` receiver must follow the return value");
            self.emit(Instr::new(Op::Move, recv, s, 0, 0), sp);
            self.emit(Instr::new(Op::Call, s, 1, 0, fmt), sp);
        }
        self.emit(Instr::three(Op::ToString, dst, s, 0), sp);
        Ok(())
    }

    /// 插值段（`ConcatN` 版本）：标量与字符串**留在原槽里**交给 `ConcatN`
    /// 直接写进结果缓冲，不再先 `ToString` 造一份中间串。
    ///
    /// 每个中间串都要在 arena 占一格并参与 GC，而 `"{i}:{s}"` 这种在循环里
    /// 每轮就会多出一次分配。只有静态类型确定为 `string` / 标量时才省这一步；
    /// 其余（`any`、对象、trait 对象）仍走 `ToString`，语义完全不变。
    fn interp_piece_raw(&mut self, e: &Expr, dst: u8, sp: Span) -> Result<(), CompileError> {
        let fmt = self.fmt_of_expr(e);
        let s = match fmt {
            Some(_) => self.expr(e)?,
            None if pure_operand(e) => self.operand(e)?,
            None => self.expr(e)?,
        };
        if let Some(fmt) = fmt {
            let recv = self.alloc()?;
            debug_assert_eq!(recv, s + 1, "the `fmt` receiver must follow the return value");
            self.emit(Instr::new(Op::Move, recv, s, 0, 0), sp);
            self.emit(Instr::new(Op::Call, s, 1, 0, fmt), sp);
            self.emit(Instr::three(Op::ToString, dst, s, 0), sp);
            return Ok(());
        }
        let scalar = matches!(
            self.slot_ty(s).or_else(|| self.static_ty_of(e)),
            Some(
                rua_analysis::Ty::Str
                    | rua_analysis::Ty::Int
                    | rua_analysis::Ty::Float
                    | rua_analysis::Ty::Bool
                    | rua_analysis::Ty::None
            )
        );
        if !scalar {
            self.emit(Instr::three(Op::ToString, dst, s, 0), sp);
        } else if s != dst {
            self.emit(Instr::new(Op::Move, dst, s, 0, 0), sp);
        }
        Ok(())
    }

    /// `"r={v}"` → 各段求值到连续槽，一条 `ConcatN` 拼出结果。
    ///
    /// 这是设计文档 §2.7 承诺的"编译期分段 + 单次分配"：`Add` 链要分配
    /// N-1 次并重拷中间结果，`ConcatN` 只分配一次。
    fn interp_pieces(
        &mut self,
        pieces: &[rua_syntax::ast::StrPiece],
        dst: u8,
        span: Span,
    ) -> Result<(), CompileError> {
        let base = self.next;
        let n = pieces.len();
        // 单段不走 `ConcatN`：那会先造一次段的字符串、再造一次结果，
        // 比直接 `ToString` 多一倍分配。`"{i}"` 这种在循环里很常见。
        if n == 1 {
            match &pieces[0] {
                rua_syntax::ast::StrPiece::Text(t) => {
                    let idx = self.consts.intern_str(t);
                    self.load_const(dst, Const::Str(idx), span);
                }
                rua_syntax::ast::StrPiece::Expr(e) => {
                    self.interp_piece_str(e, dst, e.span)?;
                }
            }
            return Ok(());
        }
        for p in pieces {
            // 每段占一个槽，段与段严格相邻 —— `ConcatN` 按 `base..base+n` 读。
            let slot = self.alloc()?;
            match p {
                rua_syntax::ast::StrPiece::Text(t) => {
                    let idx = self.consts.intern_str(t);
                    self.load_const(slot, Const::Str(idx), span);
                }
                rua_syntax::ast::StrPiece::Expr(e) => {
                    self.interp_piece_raw(e, slot, e.span)?;
                }
            }
            // 归还本段里 `expr` 用过的临时槽，保证下一段紧接在后面。
            self.free_to(slot + 1);
        }
        let n = pieces.len();
        if n == 0 {
            let idx = self.consts.intern_str("");
            self.load_const(dst, Const::Str(idx), span);
        } else {
            self.emit(Instr::three(Op::ConcatN, dst, base, n.min(255) as u8), span);
        }
        self.free_to(base);
        Ok(())
    }
}

// ---------------------------------------------------------------- 辅助

/// 这个模式里有没有绑定。`A | B` 里有绑定就拒绝 —— 各分支的槽对不上。
fn pat_has_binding(p: &Pattern) -> bool {
    match &p.kind {
        PatternKind::Binding(_) => true,
        PatternKind::Or(alts) => alts.iter().any(pat_has_binding),
        // 变体模式里的载荷也可能绑定：`A(x) | B(x)` 同样对不上槽
        PatternKind::Variant { items, .. } => items.iter().any(pat_has_binding),
        PatternKind::Struct { fields, .. } => fields.iter().any(|f| match &f.pat {
            // 简写 `{ x }` 本身就是绑定
            None => true,
            Some(sub) => pat_has_binding(sub),
        }),
        _ => false,
    }
}

/// 把路径段拆成 `(enum 名, 变体名)`：末段是变体，前面拼成 enum 名（`::` 连接）。
///
/// 段数不足 2 返回 `None` —— 单段大写名是类型模式，不是变体。
fn split_variant(segs: &[String]) -> Option<(String, &str)> {
    let n = segs.len();
    if n < 2 {
        return None;
    }
    Some((segs[..n - 1].join("::"), segs[n - 1].as_str()))
}

fn ends_with_value(b: &Block) -> bool {
    matches!(b.stmts.last(), Some(Stmt::Value { semi: false, .. }))
}

/// 这个表达式能不能被 [`Emitter::operand`] 直接引用，而不会有求值顺序问题。
///
/// 判据是"不会写任何已绑定的槽"。满足时二元运算两侧都可以直接读原槽；
/// 只要一侧不满足（比如 `x + (x = 1)`），两侧都退回 `expr` 走复制，
/// 保证左边的 `x` 读到的是右边执行**之前**的值。
fn pure_operand(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Path(p) => p.segments.len() == 1,
        ExprKind::SelfValue => true,
        ExprKind::Int(_) | ExprKind::Float(_) | ExprKind::Lit(_) => true,
        _ => false,
    }
}

fn single_text(s: &rua_syntax::lexer::StrLit) -> Option<String> {
    let mut out = String::new();
    for p in &s.parts {
        match p {
            rua_syntax::lexer::StrPart::Text(t) => out.push_str(t),
            rua_syntax::lexer::StrPart::Expr(..) => return None,
        }
    }
    Some(out)
}

/// 二元运算符对应的重载方法名。`Eq`/`Lt` 没有内建 trait，返回 `None`。
fn op_method(op: BinOp) -> Option<&'static str> {
    Some(match op {
        BinOp::Add => "add",
        BinOp::Sub => "sub",
        BinOp::Mul => "mul",
        BinOp::Div => "div",
        BinOp::Rem => "rem",
        // `Eq` trait 的方法就是 `eq`；`!=` 复用它再取反
        BinOp::Eq | BinOp::Ne => "eq",
        // `Ord` trait 的方法，返回 -1/0/1，四个比较运算符都基于它
        BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => "cmp",
        _ => return None,
    })
}

fn bin_op(op: BinOp) -> Op {
    match op {
        BinOp::Add => Op::Add,
        BinOp::Sub => Op::Sub,
        BinOp::Mul => Op::Mul,
        BinOp::Div => Op::Div,
        BinOp::Rem => Op::Rem,
        BinOp::Eq => Op::Eq,
        BinOp::Ne => Op::Ne,
        BinOp::Lt => Op::Lt,
        BinOp::Le => Op::Le,
        BinOp::Gt => Op::Gt,
        BinOp::Ge => Op::Ge,
        BinOp::BitAnd => Op::BitAnd,
        BinOp::BitOr => Op::BitOr,
        BinOp::BitXor => Op::BitXor,
        BinOp::Shl => Op::Shl,
        BinOp::Shr => Op::Shr,
        // 短路运算单独降糖，不会走到这里
        BinOp::And | BinOp::Or => Op::Nop,
    }
}

/// 复合赋值的算子 → 对应的双目运算符。`=` 没有对应项。
fn assign_binop(op: rua_syntax::ast::AssignOp) -> Option<BinOp> {
    use rua_syntax::ast::AssignOp as A;
    Some(match op {
        A::AddAssign => BinOp::Add,
        A::SubAssign => BinOp::Sub,
        A::MulAssign => BinOp::Mul,
        A::DivAssign => BinOp::Div,
        A::RemAssign => BinOp::Rem,
        A::BitAndAssign => BinOp::BitAnd,
        A::BitOrAssign => BinOp::BitOr,
        A::BitXorAssign => BinOp::BitXor,
        A::ShlAssign => BinOp::Shl,
        A::ShrAssign => BinOp::Shr,
        A::Assign => return None,
    })
}

fn assign_op(op: rua_syntax::ast::AssignOp) -> Op {
    use rua_syntax::ast::AssignOp as A;
    match op {
        A::AddAssign => Op::Add,
        A::SubAssign => Op::Sub,
        A::MulAssign => Op::Mul,
        A::DivAssign => Op::Div,
        A::RemAssign => Op::Rem,
        A::BitAndAssign => Op::BitAnd,
        A::BitOrAssign => Op::BitOr,
        A::BitXorAssign => Op::BitXor,
        A::ShlAssign => Op::Shl,
        A::ShrAssign => Op::Shr,
        A::Assign => Op::Move,
    }
}
