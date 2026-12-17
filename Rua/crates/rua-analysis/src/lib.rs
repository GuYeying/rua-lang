//! 语义分析：AST + 模块图 → 语义模型 + 诊断。
//!
//! 这个 crate 存在的理由，是把"检查"和"产码"切开：
//!
//! ```text
//! rua-syntax   文本 → AST（只有语法错误）
//! rua-analysis AST + 模块图 → 符号表 / 类型标注 / trait 表 / 诊断   ← 本 crate
//! rua-compile  语义模型 → Unit（字节码）
//! ```
//!
//! 三个消费者都只需要前两段：`rua check`、编辑器诊断、宿主 `declare` 之后的检查。
//!
//! **关键约束**：分析结果必须是**可传递的数据**，不能是"检查时顺手算出来、产码时再算一遍"。
//! 两边各算一遍是这套拆分唯一会失败的方式 —— 一旦不一致，检查说没问题、运行却炸。
//!
//! 当前覆盖（M1 收尾）：顶层符号收集、重名、struct 字段重名、impl 与 trait 的一致性。
//! 未覆盖：表达式级类型检查（M2）、模块图与跨模块符号（M2）。
//!
//! 一条贯穿全文件的规则，来自设计文档 §3.1 第 4 条"**类型链断裂即放行**"：
//! 拿不到签名的东西（导入的外部 trait、宿主注册的函数）**不猜**，直接放弃检查，
//! 而不是报一个可能是假的错。假错误比没有检查更伤。

pub mod graph;
pub mod types;

pub use graph::{
    LoadOptions, LoadedModule, ModuleGraph, load as load_module_graph,
    load_opts as load_module_graph_opts, load_with as load_module_graph_with,
};
pub use types::{FnTypes, LocalTy, Ty, TyRef, TypeTable};

use std::collections::{HashMap, HashSet};

use rua_syntax::ast::{
    Expr, ExprKind, FnDecl, ImplDecl, Item, Module, Param, Stmt, TraitDecl, TypeRef, VariantKind,
};
use rua_syntax::{Diagnostic, Severity, Span};

// ---------------------------------------------------------------- 产物

/// 一次分析的全部产物：语义模型 + 诊断。
///
/// 语义模型的具体形状随 M2 落地（表达式类型标注、模块拓扑序）。
/// 现在固定的是：**诊断与模型同属一个结构、一起传递**。
pub struct AnalyzedProgram {
    pub module: Module,
    pub symbols: Symbols,
    pub diagnostics: Vec<Diagnostic>,
    /// 表达式级类型标注（JIT 元数据的来源，§11.2）。
    pub types: TypeTable,
}

impl AnalyzedProgram {
    pub fn is_clean(&self) -> bool {
        !self.has_errors()
    }

    pub fn has_errors(&self) -> bool {
        self.diagnostics
            .iter()
            .any(|d| d.severity == Severity::Error)
    }

    pub fn error_count(&self) -> usize {
        self.diagnostics
            .iter()
            .filter(|d| d.severity == Severity::Error)
            .count()
    }
}

/// 分析期"这个名字是不是一个确定的类型"的答案表。
///
/// 必须显式传进类型推导：`Ty` 只记住名字，`Symbols` 只覆盖本模块，
/// 而推导要同时回答三个问题 —— "本文件有吗""是 `use` 进来的吗"
/// "是宿主 prelude 吗"。只在 `Ty` 层判，缺的就是后两个。
#[derive(Debug, Default)]
pub struct KnownTypes {
    pub structs: HashSet<String>,
    pub enums: HashSet<String>,
    pub traits: HashSet<String>,
    pub aliases: HashSet<String>,
    /// 宿主导出的句柄类型（`#[rua::handle]`）。
    ///
    /// 能当类型名写，但**不是** `struct`：`is_struct` 不认它，所以脚本
    /// `File { … }` 构造不了 —— 对象在宿主那边，脚本只能收一个用。
    pub handles: HashSet<String>,
    /// 可能是类型、但本层无法确认身份的名字。
    ///
    /// `use` 引入的一切、外部模块导出的全部名字、prelude 都在这里。判定它们的
    /// 真实身份需要完整模块表，那是模块图的活 —— 这里一律放行，
    /// 宁可漏报，不假报（§3.1 第 4 条）。
    pub opaque: HashSet<String>,
}

impl KnownTypes {
    /// 这个名字能不能作为一个类型使用。
    ///
    /// 内建类型与内建 trait 始终算数（`Display` 不需要 `use` 就能写）。
    pub fn has(&self, name: &str) -> bool {
        let s = short_name(name);
        // 三个不成"类型"但必须随时能写的名字：
        // * `any` / 空串 —— 用户显式放弃标注（§3.7.1），从来不需要声明；
        // * `Result` —— ADR-007 的内建约定名，值就是普通 dict。
        // `Option` 已退役（ADR-025）：可能为空写 `T?`，它没有独立类型身份。
        if s == "any" || s.is_empty() || s == "Result" {
            return true;
        }
        self.structs.contains(s)
            || self.enums.contains(s)
            || self.traits.contains(s)
            || self.aliases.contains(s)
            || self.handles.contains(s)
            || self.opaque.contains(s)
            || is_builtin_type(s)
            || builtin_trait(s).is_some()
    }

    pub fn is_struct(&self, name: &str) -> bool {
        let s = short_name(name);
        self.structs.contains(s) || self.enums.contains(s)
    }

    pub fn is_trait(&self, name: &str) -> bool {
        let s = short_name(name);
        self.traits.contains(s) || builtin_trait(s).is_some()
    }

    /// 宿主导出的句柄类型（`#[rua::handle]`）。
    ///
    /// 它和 `struct` 的唯一差别是"脚本构造不了"：`is_struct` 不认它。但作为
    /// `match` 的类型模式是合法的 —— `Value::Host` 的槽里就记着类型名，
    /// `IsType` 能判。
    pub fn is_handle(&self, name: &str) -> bool {
        self.handles.contains(short_name(name))
    }
}

fn known_types(symbols: &Symbols, external: &ExternalSymbols) -> KnownTypes {
    let mut k = KnownTypes::default();
    for n in symbols.structs.keys() {
        k.structs.insert(short_name(n).to_string());
    }
    for n in symbols.enums.keys() {
        k.enums.insert(short_name(n).to_string());
    }
    for n in symbols.traits.keys() {
        k.traits.insert(short_name(n).to_string());
    }
    for n in symbols.aliases.keys() {
        k.aliases.insert(short_name(n).to_string());
    }
    for i in &symbols.imports {
        for (local, orig) in &i.names {
            k.opaque.insert(short_name(local).to_string());
            k.opaque.insert(short_name(orig).to_string());
        }
    }
    for n in external.structs.keys() {
        k.opaque.insert(short_name(n).to_string());
    }
    for n in &external.handles {
        k.handles.insert(short_name(n).to_string());
    }
    for n in external.traits.keys() {
        k.opaque.insert(short_name(n).to_string());
    }
    for n in &external.prelude {
        k.opaque.insert(short_name(n).to_string());
    }
    for e in external.exports.values() {
        for n in &e.names {
            k.opaque.insert(short_name(n).to_string());
        }
    }
    k
}

#[derive(Debug, Default)]
pub struct Symbols {
    /// 顶层函数。脚本侧调用按名字查这张表。
    pub functions: HashMap<String, FnSig>,
    pub structs: HashMap<String, StructInfo>,
    pub enums: HashMap<String, EnumInfo>,
    pub traits: HashMap<String, TraitInfo>,
    pub impls: Vec<ImplInfo>,
    /// `type A = B;` 的类型别名表（ADR-014）。
    ///
    /// **编译期完全展开**：分析、emit、descriptor 建表都先把它换成目标类型，
    /// 所以下游任何地方都不该看到别名本身作为类型出现。
    pub aliases: HashMap<String, TypeAliasInfo>,
    /// `use` 引入的名字。M1 只用来判断"这是外部名字，别报未定义"。
    pub imports: Vec<Import>,
    /// 带 `pub` 的顶层名字：**只有这些能跨模块使用**。
    ///
    /// 默认私有。`impl` 不占名字，所以不在这里 —— impl 是类型的能力，
    /// 跨模块分派时要把所有模块的 impl 表合并（M3），不靠可见性过滤。
    pub pub_names: HashSet<String>,
    /// 顶层 `const` 常量。分析阶段求值后按使用点内联，不占 VM 槽位。
    pub consts: HashMap<String, ConstInfo>,
}

/// 编译期常量的值。
///
/// 只允许标量：变量、数组、字典、对象都可能在运行期被修改或需要堆分配，
/// 不适合作为"编译期常量"在多个使用点共享。
#[derive(Clone, Debug, PartialEq)]
pub enum ConstValue {
    None,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
}

impl ConstValue {
    pub fn ty(&self) -> Ty {
        match self {
            Self::None => Ty::None,
            Self::Bool(_) => Ty::Bool,
            Self::Int(_) => Ty::Int,
            Self::Float(_) => Ty::Float,
            Self::Str(_) => Ty::Str,
        }
    }

    pub fn display(&self) -> String {
        match self {
            Self::None => "None".to_string(),
            Self::Bool(v) => v.to_string(),
            Self::Int(v) => v.to_string(),
            Self::Float(v) => v.to_string(),
            Self::Str(v) => format!("{v:?}"),
        }
    }
}

/// 一个常量的声明与（分析完成后）求值结果。
///
/// `value: None` 表示声明已收集但求值失败；导出面仍保留名字，
/// 引用它时由分析器给出明确诊断，而不是伪装成"模块里没有这个名字"。
#[derive(Clone, Debug)]
pub struct ConstInfo {
    pub ty: TyRef,
    pub value: Option<ConstValue>,
    pub span: Span,
}

#[derive(Debug, Clone)]
pub struct FnSig {
    pub params: Vec<ParamSig>,
    pub ret: Option<TypeRef>,
    pub has_body: bool,
    /// `async fn`（ADR-067）：`ret` 是 `await` 之后的值类型，调用点给的是
    /// `Future<ret>`。声明在宿主注册表 / trait 里的签名一律 false。
    pub is_async: bool,
    pub span: Span,
}

#[derive(Debug, Clone)]
pub struct ParamSig {
    pub name: String,
    pub ty: Option<TypeRef>,
}

#[derive(Debug)]
pub struct StructInfo {
    pub fields: Vec<FieldInfo>,
    pub span: Span,
}

#[derive(Debug, Clone)]
pub struct FieldInfo {
    pub name: String,
    pub ty: TypeRef,
    pub span: Span,
}

/// 句柄的构造器：`Counter { n: 5 }` 该调哪个宿主函数、实参怎么排。
///
/// 句柄没有字段布局（对象在宿主那边），所以这里的 `params` 是**函数参数名**，
/// 不是字段名。`Counter { n: 5 }` 里的 `n` 只是借用了字面量的外形。
#[derive(Debug, Clone)]
pub struct HandleCtor {
    /// 宿主函数全名，`Counter::new`。
    pub factory: String,
    /// 参数名，按声明顺序。名字 → 位次在编译期定死。
    pub params: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct EnumInfo {
    pub variants: Vec<VariantInfo>,
    pub span: Span,
}

impl EnumInfo {
    /// 按名字找变体。`Suit::Hearts` 的末段查的就是它。
    pub fn variant(&self, name: &str) -> Option<&VariantInfo> {
        self.variants.iter().find(|v| v.name == name)
    }

    /// 这个名字是不是本 enum 的变体。
    pub fn has_variant(&self, name: &str) -> bool {
        self.variant(name).is_some()
    }

    /// 语言内建的 `Result`：`Ok(any)` / `Err(any)`。
    ///
    /// `Ok` / `Err` 是 prelude 里的名字（不写 `use` 也能用），`?` 也认这个
    /// 类型，所以**单模块编译**（没有模块图、`std/result.rua` 没进图）时必须
    /// 有一份定义。多模块时 `std.result` 会导出同名定义，`collect` 先到先得，
    /// 这份只是个兜底 —— 两边形状一致，由 `std_lib` 的单测锁住。
    ///
    /// 载荷用 `any`：`Ok` 装任何值，`Err` 也允许字符串以外的值（旧内建
    /// `Err(e)` 就是这么放的）。
    pub fn builtin_result(span: Span) -> Self {
        let any = || rua_syntax::ast::TypeRef {
            name: "any".to_string(),
            nullable: false,
            is_dyn: false,
            args: Vec::new(),
            fn_sig: None,
            span,
        };
        Self {
            variants: vec![
                VariantInfo {
                    name: "Ok".to_string(),
                    tag: 0,
                    shape: VariantShape::Tuple(vec![any()]),
                    span,
                },
                VariantInfo {
                    name: "Err".to_string(),
                    tag: 1,
                    shape: VariantShape::Tuple(vec![any()]),
                    span,
                },
            ],
            span,
        }
    }
}

/// enum 的一个变体。
///
/// `tag` 就是运行期 `$tag` 字段的值 —— 按声明顺序从 0 编。**声明顺序即 ABI**：
/// 调整变体顺序会改变已有值的语义，`layout_hash` 要把它算进去，否则旧缓存会
/// 悄悄按新顺序解读旧值。
#[derive(Debug, Clone)]
pub struct VariantInfo {
    pub name: String,
    pub tag: u32,
    pub shape: VariantShape,
    pub span: Span,
}

/// 变体的载荷形状。
///
/// 载荷留着完整的 `TypeRef`（而不是只留名字）：容器实参（`array<int>`）、
/// 可空（`int?`）、`dyn` 都在里面，构造点的类型检查才能和 struct 字面量
/// 一样严。`TypeRef` 是语法层的节点，别名字面量在检查时再展开。
#[derive(Debug, Clone, PartialEq)]
pub enum VariantShape {
    /// `A`：没有载荷，拼起来只有一个对象头 + `$tag`。
    Unit,
    /// `B(int, string)`：字段名是 `$0` / `$1`，按位置。
    Tuple(Vec<TypeRef>),
    /// `C { x: int }`：字段名就是源码里的名字。
    Struct(Vec<(String, TypeRef)>),
}

impl VariantShape {
    /// 载荷字段的个数（命名字段与位置字段都算）。
    pub fn arity(&self) -> usize {
        match self {
            VariantShape::Unit => 0,
            VariantShape::Tuple(tys) => tys.len(),
            VariantShape::Struct(fs) => fs.len(),
        }
    }

    /// 第 `i` 个载荷字段的**字段名**：位置字段是 `$0`，命名字段是源码名。
    pub fn field_name(&self, i: usize) -> Option<String> {
        match self {
            VariantShape::Unit => None,
            VariantShape::Tuple(_) => Some(format!("${i}")),
            VariantShape::Struct(fs) => fs.get(i).map(|(n, _)| n.clone()),
        }
    }

    /// 第 `i` 个载荷字段的类型引用。
    pub fn field_ty(&self, i: usize) -> Option<&TypeRef> {
        match self {
            VariantShape::Unit => None,
            VariantShape::Tuple(tys) => tys.get(i),
            VariantShape::Struct(fs) => fs.get(i).map(|(_, t)| t),
        }
    }
}

#[derive(Debug, Clone)]
pub struct TraitInfo {
    pub methods: Vec<MethodSig>,
    /// 超 trait（`trait A: B + C` 里的 `B`、`C`）。宿主导出和脚本自己声明的都走这里。
    ///
    /// **纯静态约束**：`impl A for X` 时要求 X 也实现每个 super。运行期
    /// `has` / `as` / 方法调用都只按方法名走，`any` 值更是不做检查 ——
    /// 漏了不会在运行期炸，只会让"看起来实现了 A"的断言失效。
    pub supers: Vec<String>,
    pub builtin: bool,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MethodSig {
    pub name: String,
    /// **显式**参数个数，**不含 `self`**。
    ///
    /// `self` 单独记在 `has_self` 里：这样 trait 声明与实现比对时只看"要不要接收者"
    /// 和"显式参数几个"，内置 trait（`Display::fmt`）也不必知道 self 占不占位。
    pub arity: usize,
    /// 第一个参数是不是 `self`。方法的接收者槽位就是 `r0`。
    pub has_self: bool,
    /// 显式参数的类型标注，**不含 `self`**，与 `arity` 对齐。
    /// `None` 表示这个位置没写标注 —— 半强类型里等于 `any`。
    pub params: Vec<Option<TypeRef>>,
    pub ret: Option<TypeRef>,
}

impl MethodSig {
    /// 从声明直接推出签名。`self` 只认第一个位置 —— `fn f(a, self)` 不算方法。
    pub fn of(f: &rua_syntax::ast::FnDecl) -> Self {
        Self::from_parts(&f.name, &f.params, f.ret.as_ref())
    }

    /// `trait` 里的方法声明没有函数体，走这条路。
    pub fn of_trait_method(m: &rua_syntax::ast::TraitMethod) -> Self {
        Self::from_parts(&m.name, &m.params, m.ret.as_ref())
    }

    fn from_parts(name: &str, params: &[rua_syntax::ast::Param], ret: Option<&TypeRef>) -> Self {
        let has_self = params.first().is_some_and(|p| p.name == "self");
        let skip = has_self as usize;
        Self {
            name: name.to_string(),
            arity: params.len() - skip,
            has_self,
            params: params.iter().skip(skip).map(|p| p.ty.clone()).collect(),
            ret: ret.cloned(),
        }
    }
}

/// 一条 `type A = B;`。
///
/// 目标存的是**语法层**的 `TypeRef`，不是解析后的 `Ty` —— 因为别名可以指向
/// 另一个别名，也可以指向当前还没收集完的类型。展开发生在使用点，那时符号表已齐。
#[derive(Debug, Clone)]
pub struct TypeAliasInfo {
    pub ty: TypeRef,
    pub span: Span,
}

#[derive(Debug)]
pub struct ImplInfo {
    pub trait_name: Option<String>,
    pub target: String,
    pub methods: Vec<MethodSig>,
    pub span: Span,
}

#[derive(Debug)]
pub struct Import {
    /// 模块路径，`game::entity`
    pub module: Vec<String>,
    /// `(本地绑定名, 模块里的原名)`。别名只改左边，查外部表用右边。
    pub names: Vec<(String, String)>,
    /// `use a;` —— 绑定的是模块名本身，模块里的符号**不会**进作用域。
    pub binds_module: bool,
    /// 来自 `use ...::*;`（ADR-078 补遗）。
    ///
    /// 通配是**填空**语义：只补本模块没有的名字，撞上已有声明（或另一条 `use`）
    /// 不报错也不覆盖 —— 否则 `use self::*;` 会把自己每个项都报一遍冲突。
    pub glob: bool,
    pub span: Span,
}

// ---------------------------------------------------------------- 外部声明

/// 宿主签名里的一个 `dyn Trait` 引用。
///
/// 记下它在哪个函数/方法的哪个位置、原串长什么样 —— 报错时才能指回宿主那里，
/// 而不是落在很远的地方（脚本那边要到 `impl X for ...` 才报"没有 trait X"）。
#[derive(Debug, Clone)]
pub struct HostTraitRef {
    /// `f` / `Point::new` / `int::abs`。
    pub owner: String,
    /// `"参数 2"` / `"return value"`。
    pub slot: String,
    /// 出现它的那个类型串原文（`"array<dyn Codec>"`）。
    pub ty: String,
    /// 从串里取出来的名字。串写错时也照记，报错时原样展示。
    pub trait_name: String,
    /// `dyn X` 后面跟了脚本不接受的字符：串本身就错，不该拿去查表。
    pub malformed: Option<char>,
}

/// 从一个类型串里取出所有 `dyn Trait`。
///
/// 扫全串而不只看开头：`array<dyn Codec>` / `dict<string, dyn Codec>` /
/// `Result<dyn Codec, string>` 里的同样是脚本侧必须满足的接口。
///
/// `dyn X` 后面合法的只有三种：结束、`>`、`,`（`array<…>` / `dict<…>` 的收尾）。
/// 别的字符说明宿主给的串脚本根本解析不了 —— `dyn Codec?` 就是这样：Rua 的 `?`
/// 只能跟在完整类型后面，`dyn Codec?` 连 parser 都过不去。
fn dyn_trait_refs(s: &str) -> Vec<(String, Option<char>)> {
    let mut out = Vec::new();
    let mut rest = s;
    while let Some(i) = rest.find("dyn ") {
        let after = &rest[i + 4..];
        let name: String = after
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == ':')
            .collect();
        if name.is_empty() {
            rest = after;
            continue;
        }
        let tail = after[name.len()..].trim_start();
        let bad = match tail.chars().next() {
            None | Some('>') | Some(',') => None,
            Some(c) => Some(c),
        };
        out.push((name, bad));
        rest = after;
    }
    out
}

/// 宿主注册的外部声明表。
///
/// 这是"外部 trait / 外部类型"的唯一可查来源。没有它就等于名字未定义：
/// 宿主注册的 trait 在 Rua 侧本来没有源码，宿主声明它就是它的接口投影（ADR-006 的后续形态）。
#[derive(Debug, Default)]
pub struct ExternalSymbols {
    pub traits: HashMap<String, TraitInfo>,
    pub structs: HashMap<String, Span>,
    pub fns: HashMap<String, FnSig>,
    /// 跨模块可见的编译期常量（限定名与裸名各一份键）。
    pub consts: HashMap<String, ConstInfo>,
    /// 宿主函数 / 方法签名里出现过的 `dyn Trait`：参数和返回值都算，容器里
    /// （`array<dyn X>`）也算。
    ///
    /// 声明顺序不保证 trait 先到（宿主写代码的先后自由），所以这里只记不算账；
    /// 分析入口在全部声明齐了之后核一遍，缺的报出来 —— 否则脚本侧永远满足不了
    /// 这个参数，而报错点会落在很远的地方（`impl X for ...` 才报"没有 trait X"）。
    pub host_trait_refs: Vec<HostTraitRef>,
    /// 跨模块 struct 字段表（限定名与裸名各一份键）。
    ///
    /// `structs` 只存名字和位置；少了字段类型，`p.x` 在别的模块里推不出类型，
    /// 严格检查下就成了"类型未知"。
    pub fields: HashMap<String, Vec<FieldInfo>>,
    /// 跨模块 enum 的**完整**变体表（限定名与裸名各一份键）。
    ///
    /// `structs` 里也登记了 enum 的名字（只为让 `is_struct` 认得它），
    /// 但变体、载荷、tag 都在这里 —— 少了这张表，别的模块里
    /// `Result::Ok(x)` 构造不了，`match` 也认不出变体。
    pub enums: HashMap<String, EnumInfo>,
    /// 跨模块方法签名，键是 `类型::方法`（限定名与裸名各一份）。
    ///
    /// `p.tag()` 里 `p` 来自别的模块时，`symbols.impls` 是本模块的，查不到，
    /// 返回类型就成了"未知"。
    pub methods: HashMap<String, MethodSig>,
    /// 宿主导出的**句柄**类型（`#[rua::handle]`）：`File` / `Conn` 这些。
    ///
    /// 和 `structs` 分开，因为脚本侧对它们的用法完全不同：
    /// - 不能字面量构造（`File { … }` 没有意义，字段根本不在脚本侧）
    /// - 类型名认得，能当参数 / 返回值标注
    /// - 方法走宿主挂的（`declare_builtin_method`），不查 descriptor
    pub handles: HashSet<String>,
    /// 句柄的构造器：`Counter { n: 5 }` 编译成一次宿主工厂调用。
    ///
    /// 键是脚本侧的句柄类型名；值说清"调哪个工厂""参数名怎么排"。
    /// 没有登记的句柄**构造不了** —— `File { … }` 还是报"不是 struct"，
    /// 这条通道只对写了 `fn new(...) -> Self` 的类型开门。
    pub handle_ctors: HashMap<String, HandleCtor>,
    /// 内建类型上的方法签名，键是 `(类型名, 方法名)`（`("string", "split")`）。
    ///
    /// `string` 没有 `impl` 也没有 descriptor，`"a,b".split(",")` 的类型推导
    /// 只能靠这张表 —— 少了它返回类型是 `any`、参数也不检查（和 ADR-037 修的
    /// 跨模块调用是同一类静默降级）。由 `rua-std` 的 `declare` 填。
    pub builtin_methods: HashMap<(String, String), FnSig>,
    /// 外部表是否"完备"。
    ///
    /// - `false`（默认）：导入但查不到声明的 trait 只报 **warning** 并跳过方法检查
    ///   —— 模块图还没建立时，编译器无法区分"真不存在"和"还没加载"。
    /// - `true`：调用方已经加载完模块/装完宿主声明，查不到就是**真不存在**，报 error。
    pub assume_complete: bool,
    /// 无需 `use` 即可见的名字（宿主注册的 prelude）。
    ///
    /// 与"依赖模块导出的表"共用 `traits` / `structs` / `fns` 三张表，用这个集合区分
    /// 可见性：在里面的是 prelude（预先加载好的声明），不在里面的必须被 `use` 引入。
    pub prelude: HashSet<String>,
    /// 已加载模块的逻辑名（`game.entity`）。`use` 的名字解析要靠它判断
    /// "这一段是模块还是项"。**只放从当前模块看得见的那些**（`pub mod` 链，
    /// ADR-078 补遗）。
    pub modules: HashSet<String>,
    /// 存在、但从当前模块**穿不过去**的模块（`mod b` 没写 `pub`）。
    ///
    /// 分开记是为了诊断能说"`a.b` 是私有的"而不是"没有 `a.b`" ——
    /// 一个是漏了 `pub`，一个是写错了名字，改法完全不同。
    pub private_modules: HashSet<String>,
    /// 入口模块的逻辑名（`main`）。`crate::` / `self::` / `super::` 的路径
    /// 归一化要用它把"根模块"与"crate 根作用域"对应起来（ADR-078）。
    pub root: String,
    /// 依赖模块里**没带 `pub`** 的名字。查不到且命中这里时，报"是私有的"
    /// 而不是"不存在" —— 两种错因的修法完全不同。
    pub private: HashSet<String>,
    /// 每个依赖模块的导出面：`模块逻辑名 → (pub 名, 私有名)`。
    ///
    /// 只有它才能回答"`a` 里到底有没有 `X`"。`traits` / `structs` / `fns`
    /// 是按名字合并的视图，回答不了归属问题。
    pub exports: HashMap<String, ModuleExports>,
    /// **全程序**的 impl 表：`(trait 名, 目标类型名)`。
    ///
    /// 不受 `pub` 过滤 —— impl 是类型的能力，不是名字（§3.6.1）。
    /// 之所以是"全程序"而不是"依赖合并"，是因为 `impl A for T` 可以写在
    /// 第三个模块里；只看直接依赖会漏，漏了就会对合法代码报错。
    pub impls: Vec<(Option<String>, String)>,
}

/// 一个模块对外暴露了什么。
///
/// 分成两个集合是为了让诊断说清错因：**有但私有** vs **压根没有**，
/// 一个是忘了开 `pub`，一个是拼错了名字。
#[derive(Debug, Default, Clone)]
pub struct ModuleExports {
    /// 带 `pub` 的名字（可跨模块使用）。
    pub names: HashSet<String>,
    /// 不带 `pub` 的名字（存在，但出不来）。
    pub private: HashSet<String>,
}

/// 类型引用的源码形状：`array<int>?`、`dyn Shape`、`function(int) -> int`。
fn ty_text(t: &TypeRef) -> String {
    if let Some(sig) = &t.fn_sig {
        let ps: Vec<String> = sig.params.iter().map(ty_text).collect();
        return match &sig.ret {
            Some(r) => format!("function({}) -> {}", ps.join(", "), ty_text(r)),
            None => format!("function({})", ps.join(", ")),
        };
    }
    let mut s = String::new();
    if t.is_dyn {
        s.push_str("dyn ");
    }
    s.push_str(&t.name);
    if !t.args.is_empty() {
        let args: Vec<String> = t.args.iter().map(ty_text).collect();
        s.push('<');
        s.push_str(&args.join(", "));
        s.push('>');
    }
    if t.nullable {
        s.push('?');
    }
    s
}

/// 这个键是不是另一条限定名键的裸名别名（`P` 之于 `demo::P`）。
fn is_alias(k: &str, keys: &std::collections::HashSet<String>) -> bool {
    let suffix = format!("::{k}");
    keys.iter().any(|o| o != k && o.ends_with(&suffix))
}

fn method_text(m: &MethodSig) -> String {
    let mut ps: Vec<String> = Vec::new();
    if m.has_self {
        ps.push("self".to_string());
    }
    for p in &m.params {
        ps.push(p.as_ref().map(ty_text).unwrap_or_else(|| "any".to_string()));
    }
    let ret = m
        .ret
        .as_ref()
        .map(|r| format!(" -> {}", ty_text(r)))
        .unwrap_or_default();
    format!("fn {}({}){}", m.name, ps.join(", "), ret)
}

fn fn_text(name: &str, f: &FnSig) -> String {
    let ps: Vec<String> = f
        .params
        .iter()
        .map(|p| match &p.ty {
            Some(t) => format!("{}: {}", p.name, ty_text(t)),
            None => p.name.clone(),
        })
        .collect();
    let ret = f
        .ret
        .as_ref()
        .map(|r| format!(" -> {}", ty_text(r)))
        .unwrap_or_default();
    format!(
        "{}fn {}({}){}",
        if f.is_async { "async " } else { "" },
        name,
        ps.join(", "),
        ret
    )
}

impl ExternalSymbols {
    /// 渲染成一份 Rua 语法的接口清单。
    ///
    /// 这是给**人**看的产物，不是输入：它不进 `load_module_graph`，删掉也不影响
    /// 编译，永远不要回灌给编译器 —— 一旦回灌就回到"两份声明要同步"的老路。
    /// 存在的意义只有一个：`.ruai` 作为输入下线之后，宿主导出了哪些类型、
    /// 字段、方法、句柄，得有个地方能读，而不是回 Rust 源码翻宏。
    ///
    /// 表里限定名与裸名各存一份（`P` 与 `demo::P`），这里按"谁是谁的后缀"
    /// 去重只留限定名；输出按名字排序，保证两次调用逐字节一致 —— 否则快照
    /// 测试会因为 `HashMap` 的迭代顺序随机而假红。
    pub fn render_rua(&self) -> String {
        let mut out = String::from(
            "// generated from the host's declarations — do not edit, do not compile\n\n",
        );

        // ---- 类型：struct 与 enum 共用 `structs` 表登记名字，按 `enums` 分开
        let struct_keys: std::collections::HashSet<String> = self.structs.keys().cloned().collect();
        let mut structs: Vec<&String> = self
            .structs
            .keys()
            .filter(|k| !self.enums.contains_key(*k))
            .filter(|k| !is_alias(k, &struct_keys))
            .collect();
        structs.sort();
        for name in structs {
            match self.fields.get(name) {
                Some(fields) if !fields.is_empty() => {
                    let fs: Vec<String> = fields
                        .iter()
                        .map(|f| format!("{}: {}", f.name, ty_text(&f.ty)))
                        .collect();
                    out.push_str(&format!("struct {name} {{ {} }}\n", fs.join(", ")));
                }
                _ => out.push_str(&format!("struct {name}\n")),
            }
        }

        let enum_keys: std::collections::HashSet<String> = self.enums.keys().cloned().collect();
        let mut enums: Vec<&String> = self
            .enums
            .keys()
            .filter(|k| !is_alias(k, &enum_keys))
            .collect();
        enums.sort();
        for name in enums {
            let variants: Vec<String> = self.enums[name]
                .variants
                .iter()
                .map(|v| match &v.shape {
                    VariantShape::Unit => v.name.clone(),
                    VariantShape::Tuple(ts) => {
                        let ts: Vec<String> = ts.iter().map(ty_text).collect();
                        format!("{}({})", v.name, ts.join(", "))
                    }
                    VariantShape::Struct(fs) => {
                        let fs: Vec<String> = fs
                            .iter()
                            .map(|(n, t)| format!("{n}: {}", ty_text(t)))
                            .collect();
                        format!("{} {{ {} }}", v.name, fs.join(", "))
                    }
                })
                .collect();
            out.push_str(&format!("enum {name} {{ {} }}\n", variants.join(", ")));
        }

        // ---- 句柄：能标注、能调方法，但脚本造不出来
        let mut handles: Vec<&String> = self.handles.iter().collect();
        handles.sort();
        for h in handles {
            out.push_str(&format!("handle {h}\n"));
        }

        // ---- trait
        let mut traits: Vec<&String> = self.traits.keys().collect();
        traits.sort();
        for name in traits {
            let t = &self.traits[name];
            let supers = if t.supers.is_empty() {
                String::new()
            } else {
                format!(": {}", t.supers.join(" + "))
            };
            let ms: Vec<String> = t.methods.iter().map(method_text).collect();
            out.push_str(&format!("trait {name}{supers} {{ {} }}\n", ms.join("; ")));
        }

        // ---- 宿主函数
        //
        // 跳过 `__std_*`：那是 `rua-std` 注册实现用的内部名，脚本里直接调用
        // 等于绕过类型契约（`std/math.rua` 的注释原话）。标准库对外的可读
        // 接口是 `std/*.rua` 的 `pub fn`，本来就在仓库里，不需要从这里导。
        let mut fns: Vec<&String> = self
            .fns
            .keys()
            .filter(|k| !k.starts_with("__std_"))
            .collect();
        fns.sort();
        for name in fns {
            out.push_str(&fn_text(name, &self.fns[name]));
            out.push('\n');
        }

        // ---- impl 方法：键是 `类型::方法`，按类型分组
        let mut groups: std::collections::HashMap<&str, Vec<&MethodSig>> =
            std::collections::HashMap::new();
        for (key, m) in &self.methods {
            if let Some((ty, _)) = key.rsplit_once("::") {
                groups.entry(ty).or_default().push(m);
            }
        }
        let mut tys: Vec<&&str> = groups.keys().collect();
        tys.sort();
        for ty in tys {
            let mut ms = groups[*ty].clone();
            ms.sort_by(|a, b| a.name.cmp(&b.name));
            let body: Vec<String> = ms.iter().map(|m| method_text(m)).collect();
            out.push_str(&format!("impl {ty} {{ {} }}\n", body.join("; ")));
        }

        // ---- 内建类型上的方法（`"a,b".split(",")`、`p.norm()` 那一类）
        //
        // 这张表按定义就是"类型上的方法"，所以 `self` 一律补上；参数名宿主管道
        // 里只有 `a0` / `a1`（`declare_builtin_method` 只收类型），照原样印。
        let mut builtin: Vec<&(String, String)> = self.builtin_methods.keys().collect();
        builtin.sort();
        for (ty, name) in builtin {
            let f = &self.builtin_methods[&(ty.clone(), name.clone())];
            let mut ps: Vec<String> = vec!["self".to_string()];
            for p in &f.params {
                ps.push(p.ty.as_ref().map(ty_text).unwrap_or_else(|| "any".to_string()));
            }
            let ret = f
                .ret
                .as_ref()
                .map(|r| format!(" -> {}", ty_text(r)))
                .unwrap_or_default();
            out.push_str(&format!(
                "impl {ty} {{ fn {name}({}){} }}\n",
                ps.join(", "),
                ret
            ));
        }

        out
    }

    /// 把宿主 `globals` 的能力表并入某个模块的外部表。
    ///
    /// 用**完整解构**而不是逐个 `into.x` 搬运：以后 `ExternalSymbols` 加字段，
    /// 这里会编译失败（`pattern does not mention field`）。历史上漏搬过三次，
    /// 症状完全一样 —— 编译能过、运行也对，但整个模块的外部表退回 `any`：
    /// `resolve_use` 用 `join("::")` 去比点分隔的逻辑名、`resolve_fn` 没展开
    /// 模块别名、`merge` 漏了 `builtin_methods`。
    ///
    /// 明确不搬的两类，解构里逐个写 `_` 而不是用 `..`：
    /// - 模块图专属（`modules` / `private_modules` / `root` / `private` / `exports`），
    ///   globals 上没有意义；
    /// - 全程序状态，不从 globals 分发：
    ///   `host_trait_refs` 由 `graph.rs` 直接在 `globals` 上核一遍（不经过模块表），
    ///   `impls` 目前只有模块自己的 `symbols.impls` 写入，`ExternalSymbols` 上
    ///   没有宿主的写入口（`external.impls` 只作全程序汇总的起点）。
    pub fn absorb_globals(&mut self, from: &ExternalSymbols) {
        let ExternalSymbols {
            // 能力表：合并。已有的不覆盖 —— globals 是"补"，不是"盖"。
            traits,
            structs,
            fns,
            consts,
            fields,
            enums,
            methods,
            handles,
            builtin_methods,
            prelude,
            // 模块图专属状态
            modules: _,
            private_modules: _,
            root: _,
            private: _,
            exports: _,
            // 全程序状态
            assume_complete: _,
            impls: _,
            host_trait_refs: _,
            handle_ctors,
        } = from;

        // `prelude` 是"不需要 `use` 就能见"的名字集合，按集合语义并进去
        self.prelude.extend(prelude.iter().cloned());

        for (name, info) in traits {
            self.traits
                .entry(name.clone())
                .or_insert_with(|| info.clone());
        }
        for (name, span) in structs {
            self.structs.entry(name.clone()).or_insert(*span);
        }
        for (name, list) in fields {
            self.fields
                .entry(name.clone())
                .or_insert_with(|| list.clone());
        }
        for (name, sig) in methods {
            self.methods
                .entry(name.clone())
                .or_insert_with(|| sig.clone());
        }
        for (name, sig) in fns {
            self.fns.entry(name.clone()).or_insert_with(|| sig.clone());
        }
        for (name, info) in consts {
            self.consts
                .entry(name.clone())
                .or_insert_with(|| info.clone());
        }
        // 宿主导出的句柄类型同样是"全局能力"：漏了这一句，`ExternalSymbols` 里
        // 明明登记了 `File`，分析期却当它是未知名字。
        self.handles.extend(handles.iter().cloned());
        // 构造器同理：少了它，脚本侧 `Counter { n: 5 }` 会报"不能由脚本构造"，
        // 即使宿主明明写了 `fn new`。
        for (ty, ctor) in handle_ctors {
            self.handle_ctors
                .entry(ty.clone())
                .or_insert_with(|| ctor.clone());
        }
        for (name, info) in enums {
            self.enums
                .entry(name.clone())
                .or_insert_with(|| info.clone());
        }
        // 内建类型的方法签名（`string.split`）也是全局能力，和宿主函数一样
        // 不需要 `use` —— 漏了这一句，`"a,b".split(",")` 的返回类型是 `any`、
        // 参数也不检查（ADR-037）。
        for (key, sig) in builtin_methods {
            self.builtin_methods
                .entry(key.clone())
                .or_insert_with(|| sig.clone());
        }
    }

    /// 登记一个宿主模块名（`#[rua::module(name = "demo")]` 展开时调）。
    ///
    /// 它让脚本能 `use demo;` / `use demo::Codec;` —— 这些名字在脚本里没有源码，
    /// 只有宿主注册过的东西；不登记的话 `use` 会去找 `demo.rua` 然后报"模块未找到"。
    ///
    /// 导出面从已经声明的名字里按前缀收（`demo::Codec` → `Codec`），所以要放在
    /// 成员声明之后调 —— `#[rua::module]` 生成的 `declare` 就是这么排的。
    pub fn declare_module(&mut self, name: &str) {
        self.modules.insert(name.to_string());
        let prefix = format!("{name}::");
        let mut names: Vec<String> = Vec::new();
        for k in self
            .traits
            .keys()
            .chain(self.structs.keys())
            .chain(self.fns.keys())
            .chain(self.consts.keys())
        {
            if let Some(rest) = k.strip_prefix(&prefix) {
                names.push(rest.to_string());
            }
        }
        let face = self.exports.entry(name.to_string()).or_default();
        face.names.extend(names);
    }

    /// 这个逻辑名是不是宿主模块 —— 显式登记过（[`Self::declare_module`]），
    /// 或者有带该前缀的声明（`demo::Codec` 里能看出有 `demo`）。
    pub fn has_module(&self, name: &str) -> bool {
        if self.modules.contains(name) {
            return true;
        }
        let prefix = format!("{name}::");
        self.traits
            .keys()
            .chain(self.structs.keys())
            .chain(self.fns.keys())
            .chain(self.consts.keys())
            .any(|k| k.starts_with(&prefix))
    }

    /// 声明一个宿主函数：名字 + 参数个数，其余一律"未标注"。
    ///
    /// `ty = None` / `ret = None` 在这里是**故意的**：宿主函数的签名由嵌入方
    /// 自己保证，语言侧不该替它编一份类型出来 —— 编了就会在调用点做静态检查，
    /// 而那种检查的依据（C 侧的函数指针）语言根本看不到。
    ///
    /// 和 `Compiler::with_host` 的分工：这里管**检查**（别报"未知函数"），
    /// 那边管**发指令**（名字解析成 `call_host`）。两边注册同一个名字。
    pub fn declare_host_fn(&mut self, name: &str, arity: usize) {
        self.declare_host_fn_typed(name, arity, None);
    }

    /// 带返回类型的宿主函数声明。
    ///
    /// 不写返回类型 = `any`，那时脚本里要拿它当 `int` 用必须 `as int`
    /// （ADR-030 的"`any` 进 `T` 要断言"）。宿主函数几乎都有确定的返回类型，
    /// 写清楚才不用每处都补 `as` —— 这不是放松检查，是把契约从调用点挪到声明点。
    ///
    /// 参数类型仍是"未标注"：C 侧怎么校验是嵌入方的事，语言侧不替它编。
    /// 要标注请用 [`Self::declare_host_fn_full`]。
    pub fn declare_host_fn_typed(&mut self, name: &str, arity: usize, ret: Option<&str>) {
        self.fns.insert(
            name.to_string(),
            FnSig {
                params: (0..arity)
                    .map(|i| ParamSig {
                        name: format!("a{i}"),
                        ty: None,
                    })
                    .collect(),
                ret: ret.and_then(type_ref_from_str),
                has_body: false,
                is_async: false,
                span: Span::empty(),
            },
        );
    }

    /// 完整的宿主函数声明：名字 + 每个参数的类型 + 返回类型（ADR-034）。
    /// 类型写成源码里的样子：`"int"`、`"string?"`、`"array<int>"`、
    /// `"dict<string, int>"`。返回类型的 `None` = `any`（要断言才能当具体类型用）。
    ///
    /// **为什么参数也要标注**：不标注时 `时钟("不是数字")` 编译期一句话不说，
    /// 到宿主里才靠 `vm.host_text(&args[0])` 发现 —— 错误位置从"你写错的那一行"
    /// 挪到了"宿主函数内部"。语言侧能查就查，这正是静态检查存在的理由。
    ///
    /// 标注写 `"any"` 表示"什么都能进"，和完全不标注等价；写具体类型才会检查。
    ///
    /// 解析不出结构（尖括号不配对）的参数按"未标注"处理：那是嵌入方写错了类型串，
    /// 报错的位置也不在脚本里，静默退化成不检查比让程序起不来更合适。
    ///
    /// 类型串写脚本里的样子（`"int"`、`"string?"`、`"Point"`）。宿主类型的
    /// 末段名会按已知表补全成全名（`Point` → `demo::Point`，见 [`Self::resolve_name`]）。
    /// 带参数名的宿主函数声明。
    ///
    /// `params` 每项是 `(参数名, 类型串)`。名字只用于两处：`render_rua` 输出
    /// 可读签名（否则一律印 `a0`），以及句柄构造按名取实参（`Counter{n: 5}`
    /// 得知道 `n` 排在参数表第几位）。运行期不看名字。
    pub fn declare_host_fn_named(
        &mut self,
        name: &str,
        params: &[(&str, &str)],
        ret: Option<&str>,
    ) {
        // 记下每个 `dyn Trait`（参数和返回值都算），等分析入口统一核对导出没导出
        for (i, (_, p)) in params.iter().enumerate() {
            for (trait_name, malformed) in dyn_trait_refs(p) {
                self.host_trait_refs.push(HostTraitRef {
                    owner: name.to_string(),
                    slot: format!("argument {}", i + 1),
                    ty: (*p).to_string(),
                    trait_name,
                    malformed,
                });
            }
        }
        if let Some(r) = ret {
            for (trait_name, malformed) in dyn_trait_refs(r) {
                self.host_trait_refs.push(HostTraitRef {
                    owner: name.to_string(),
                    slot: "return value".to_string(),
                    ty: r.to_string(),
                    trait_name,
                    malformed,
                });
            }
        }
        let params: Vec<ParamSig> = params
            .iter()
            .map(|(n, p)| ParamSig {
                name: (*n).to_string(),
                ty: self.ty_ref(p),
            })
            .collect();
        let ret = ret.and_then(|r| self.ty_ref(r));
        self.fns.insert(
            name.to_string(),
            FnSig {
                params,
                ret,
                has_body: false,
                is_async: false,
                span: Span::empty(),
            },
        );
    }

    /// 不带参数名的版本：名字填 `a0` / `a1`，旧调用方不用改。
    pub fn declare_host_fn_full(&mut self, name: &str, params: &[&str], ret: Option<&str>) {
        let owned: Vec<String> = (0..params.len()).map(|i| format!("a{i}")).collect();
        let named: Vec<(&str, &str)> = owned
            .iter()
            .map(String::as_str)
            .zip(params.iter().copied())
            .collect();
        self.declare_host_fn_named(name, &named, ret);
    }

    /// 内建类型的方法声明（`string.split`）。
    ///
    /// `params` **不含接收者**：方法调用点 `s.split(",")` 只写 1 个实参，
    /// 而自由函数 `string::split(s, ",")` 写 2 个。两条声明各自完整，
    /// 实现共用一份（VM 调方法时把接收者塞进 `args[0]`，见 ADR-037）。
    pub fn declare_builtin_method(
        &mut self,
        ty: &str,
        name: &str,
        params: &[&str],
        ret: Option<&str>,
    ) {
        // 方法参数里的 `dyn Trait` 同样是脚本侧必须满足的接口，跟着核对
        for (i, p) in params.iter().enumerate() {
            for (trait_name, malformed) in dyn_trait_refs(p) {
                self.host_trait_refs.push(HostTraitRef {
                    owner: format!("{ty}::{name}"),
                    slot: format!("argument {}", i + 1),
                    ty: (*p).to_string(),
                    trait_name,
                    malformed,
                });
            }
        }
        if let Some(r) = ret {
            for (trait_name, malformed) in dyn_trait_refs(r) {
                self.host_trait_refs.push(HostTraitRef {
                    owner: format!("{ty}::{name}"),
                    slot: "return value".to_string(),
                    ty: r.to_string(),
                    trait_name,
                    malformed,
                });
            }
        }
        self.builtin_methods.insert(
            (ty.to_string(), name.to_string()),
            FnSig {
                params: params
                    .iter()
                    .enumerate()
                    .map(|(i, p)| ParamSig {
                        name: format!("a{i}"),
                        ty: self.ty_ref(p.as_ref()),
                    })
                    .collect(),
                ret: ret.and_then(|r| self.ty_ref(r)),
                has_body: false,
                is_async: false,
                span: Span::empty(),
            },
        );
    }

    /// 宿主签名里写的类型名只有末段（`Vec2`），导出的名字可能带模块前缀
    /// （`demo::Vec2` —— `#[rua::module]` 注入的）。精确命中优先；否则找唯一一条
    /// `*::Vec2`；找不到或有多条就原样返回（下游当"未标注"处理，和以前一样）。
    ///
    /// 这不是猜：脚本自己在 `mod demo` 里写 `Vec2` 也是这么逐级找到 `demo::Vec2`
    /// 的（`qualify_type_name`）。歧义时宁可不认，也不挑一个顺眼的。
    pub fn resolve_name(&self, name: &str) -> String {
        if name.is_empty() || name.contains("::") {
            return name.to_string();
        }
        if self.structs.contains_key(name) || self.traits.contains_key(name) {
            return name.to_string();
        }
        let suffix = format!("::{name}");
        let mut hit: Option<&str> = None;
        for k in self.structs.keys().chain(self.traits.keys()) {
            if !k.ends_with(&suffix) {
                continue;
            }
            if hit.is_some() {
                return name.to_string();
            }
            hit = Some(k.as_str());
        }
        match hit {
            Some(k) => k.to_string(),
            None => name.to_string(),
        }
    }

    fn normalize_ref(&self, t: rua_syntax::ast::TypeRef) -> rua_syntax::ast::TypeRef {
        rua_syntax::ast::TypeRef {
            name: self.resolve_name(&t.name),
            nullable: t.nullable,
            is_dyn: t.is_dyn,
            args: t
                .args
                .into_iter()
                .map(|a| self.normalize_ref(a))
                .collect(),
            fn_sig: t.fn_sig.map(|f| {
                Box::new(rua_syntax::ast::FnTypeRef {
                    params: f.params.into_iter().map(|p| self.normalize_ref(p)).collect(),
                    ret: f.ret.map(|r| self.normalize_ref(r)),
                })
            }),
            span: t.span,
        }
    }

    /// 解析类型串并按已知类型补全名字 —— 所有 `declare_*` 都走这里。
    fn ty_ref(&self, s: &str) -> Option<rua_syntax::ast::TypeRef> {
        type_ref_from_str(s).map(|t| self.normalize_ref(t))
    }

    /// 一个脚本名只能对应一个类型。
    ///
    /// 宏看不见彼此：两个平级 `#[rua::module]`、根级 `#[rua::ty]` 和模块里的
    /// 同名类型，proc macro 展开哪一边都不知道另一边导出了什么（没有全局符号
    /// 表）。能撞的地方只剩这里 —— 所有声明都过同一个 `ExternalSymbols`。
    /// 早于脚本加载就报停，比让后一个静默覆盖、最后在脚本里报
    /// "`struct P` 没有字段 `x`"清楚得多。
    ///
    /// `enum` 也登记在 `structs` 里（`is_struct` 靠它认 `Point::A` 构造路径），
    /// 所以 struct 和 enum 互相查；trait 单独一套，和类型不同名空间。
    #[track_caller]
    fn claim(&self, name: &str, this: &str) {
        let prev = if this == "trait" {
            self.traits.contains_key(name).then_some("trait")
        } else if self.enums.contains_key(name) {
            Some("enum")
        } else if self.structs.contains_key(name) {
            Some("struct")
        } else {
            None
        };
        if let Some(prev) = prev {
            panic!(
                "conflicting host exports: `{name}` is already declared as {prev} and is declared here as {this}.  A script name maps to exactly one type — rename one of the Rust types and its script name follows."
            );
        }
    }

    /// 声明一个宿主 trait：名字 + 方法表。
    ///
    /// 每个方法是 `(方法名, 参数类型串, 返回类型串)`。参数串里第一个写 `"self"`
    /// 表示带接收者，和脚本里的写法一致 —— `fn take(self, dmg: int)` 就是
    /// `("take", &["self", "int"], None)`。接收者不计入 `arity`。
    ///
    /// 这是宿主注册 trait 的唯一入口。接口文件删掉之后，`#[rua::interface]`
    /// 生成的 `__rua_interface_<Trait>` 就调它，把 Rust trait 的形状交给分析器。
    /// 不注册的 trait 在脚本里 `impl` 时只能拿到 warning（"导入但查不到声明"）。
    pub fn declare_trait(&mut self, name: &str, methods: &[(&str, &[&str], Option<&str>)]) {
        self.declare_trait_with_supers(name, &[], methods);
    }

    /// 带超 trait 的版本：`trait A: B + C` 里的 `B`、`C`。
    ///
    /// 超 trait 只参与静态检查 —— `impl A for X` 要求 X 也实现每个 super。
    /// 运行期不做任何检查（`has` / `as` / 方法调用都只按方法名走，`any` 更不查）。
    ///
    /// 类型串和返回串都泛型化：宏生成的签名里宿主类型名来自 `<T as RuaTy>::NAME`，
    /// 拼出来是运行期的 `String`。
    #[track_caller]
    pub fn declare_trait_with_supers(
        &mut self,
        name: &str,
        supers: &[&str],
        methods: &[(&str, &[&str], Option<&str>)],
    ) {
        self.claim(name, "trait");
        let methods = methods
            .iter()
            .map(|(m, params, ret)| {
                let has_self = params.first() == Some(&"self");
                let skip = has_self as usize;
                MethodSig {
                    name: m.to_string(),
                    arity: params.len() - skip,
                    has_self,
                    params: params
                        .iter()
                        .skip(skip)
                        .map(|p| self.ty_ref(p))
                        .collect(),
                    ret: ret.and_then(|r| self.ty_ref(r)),
                }
            })
            .collect();
        self.traits.insert(
            name.to_string(),
            TraitInfo {
                methods,
                supers: supers.iter().map(|s| s.to_string()).collect(),
                builtin: false,
                span: Span::empty(),
            },
        );
        // 先加载好的声明，和标准库一样不需要 `use`
        self.prelude.insert(name.to_string());
    }

    /// 声明一个宿主 struct：名字 + 字段表 `(字段名, 类型串)`。
    ///
    /// 类型串写成脚本里的样子（`"int"`、`"string?"`、`"array<int>"`）。
    /// 解析不出的字段会被跳过 —— 名字还认得，只是那个字段的类型推不出来。
    ///
    /// 这是宿主注册类型的唯一入口；`#[rua::ty]` 生成的 `__rua_ty_<Name>` 调它。
    #[track_caller]
    pub fn declare_struct(&mut self, name: &str, fields: &[(&str, &str)]) {
        self.claim(name, "struct");
        self.structs.insert(name.to_string(), Span::empty());
        let parsed: Vec<FieldInfo> = fields
            .iter()
            .filter_map(|(f, t)| {
                Some(FieldInfo {
                    name: f.to_string(),
                    ty: self.ty_ref(t)?,
                    span: Span::empty(),
                })
            })
            .collect();
        self.fields.insert(name.to_string(), parsed);
        self.prelude.insert(name.to_string());
    }

    /// 宿主导出**句柄**类型（`#[rua::handle]`）。
    ///
    /// 只登记名字：脚本侧认得它（能当参数 / 返回值标注），但**造不出来** ——
    /// 对象在 Rust 那边，脚本手里只有一个引用。所以这里不写 `structs`
    /// （那会被当成"有字段表、可字面量构造"），单独进 `handles`。
    #[track_caller]
    pub fn declare_handle(&mut self, name: &str) {
        self.claim(name, "handle");
        self.handles.insert(name.to_string());
        self.prelude.insert(name.to_string());
    }

    /// 给句柄登记一个构造器：`Counter { n: 5 }` → `Counter::new(5)` 那一次调用。
    ///
    /// `params` 是**参数名**，按位置排。脚本侧 `Counter { n: 5 }` 靠它把名字映射
    /// 到实参位次；顺序写错、名字拼错都在编译期报，不到运行期。
    ///
    /// 只有返回自身的那一个关联函数该调这里。普通关联函数（`Point::origin`）
    /// 走 `declare_host_fn_named` —— 它们不产生句柄。
    pub fn declare_handle_ctor(&mut self, ty: &str, factory: &str, params: &[&str]) {
        self.handle_ctors.insert(
            ty.to_string(),
            HandleCtor {
                factory: factory.to_string(),
                params: params.iter().map(|p| p.to_string()).collect(),
            },
        );
    }

    /// 这个句柄类型的构造器（没有就是 `None`，脚本构造不了）。
    pub fn handle_ctor(&self, ty: &str) -> Option<&HandleCtor> {
        self.handle_ctors.get(ty).or_else(|| {
            let short = ty.rsplit("::").next().unwrap_or(ty);
            self.handle_ctors.get(short)
        })
    }

    /// 这个名字是不是宿主导出的句柄类型。
    pub fn is_handle(&self, name: &str) -> bool {
        self.handles.contains(name)
    }

    /// 宿主导出 enum 的形状。
    ///
    /// `variants` 每项是 `(变体名, tag, 载荷)`，`tag` 由宿主给 —— 脚本侧的
    /// `$tag` 按声明顺序从 0 编，宿主跟着写同一个数就行（声明顺序即 ABI）。
    ///
    /// 载荷用一串字符串表示，三种形态靠它区分：
    /// - `&[]` —— 单元变体（`Red`）
    /// - `&["int", "string"]` —— 元组载荷（`Rgb(int, int, int)`）
    /// - `&["x:int", "y:int"]` —— 具名字段（`Pt { x: int }`），带冒号就是具名
    #[track_caller]
    pub fn declare_enum(&mut self, name: &str, variants: &[(&str, u32, &[&str])]) {
        self.claim(name, "enum");
        let mut out = Vec::new();
        for (vname, tag, payload) in variants {
            let shape = if payload.is_empty() {
                VariantShape::Unit
            } else if payload.iter().all(|p| !p.contains(':')) {
                VariantShape::Tuple(
                    payload
                        .iter()
                        .filter_map(|p| self.ty_ref(p))
                        .collect(),
                )
            } else {
                VariantShape::Struct(
                    payload
                        .iter()
                        .filter_map(|p| {
                            let (n, t) = p.split_once(':')?;
                            Some((n.trim().to_string(), self.ty_ref(t.trim())?))
                        })
                        .collect(),
                )
            };
            out.push(VariantInfo {
                name: vname.to_string(),
                tag: *tag,
                shape,
                span: Span::empty(),
            });
        }
        self.enums.insert(
            name.to_string(),
            EnumInfo {
                variants: out,
                span: Span::empty(),
            },
        );
        // `structs` 里也登记一份名字：`is_struct` 认它，`Point::A` 的构造路径才走得通
        self.structs.insert(name.to_string(), Span::empty());
        self.prelude.insert(name.to_string());
    }
}

// ---------------------------------------------------------------- 入口

/// 分析一个已解析的模块（不带外部声明）。
pub fn analyze(module: Module) -> AnalyzedProgram {
    analyze_with(module, &ExternalSymbols::default())
}

/// 带外部声明表分析。
///
/// **单模块视图**：一个 `Module` 装不下多个模块节点，所以 `mod a { ... }`
/// 在这里被展平成名字前缀（见 [`rua_syntax::ast::flatten_mods`]）。
/// 语言语义以模块图为准（ADR-078）：要走严格的 `pub` 边界、`mod` 内 `use`
/// 作用域与 `mod a;`，用 [`crate::load_module_graph`] + `Compiler::compile_graph`。
pub fn analyze_with(mut module: Module, external: &ExternalSymbols) -> AnalyzedProgram {
    rua_syntax::ast::flatten_mods(&mut module);
    let (symbols, types, diagnostics) = analyze_parts(&module, external, "");
    AnalyzedProgram {
        module,
        symbols,
        diagnostics,
        types,
    }
}

/// 只借用 AST 做分析，产出"符号表 + 类型标注 + 诊断"。
///
/// 模块图要对同一棵树跑两遍（先收集导出、再带跨模块外部表复查），
/// 所以这里不能吃掉 `Module`。
pub fn analyze_parts(
    module: &Module,
    external: &ExternalSymbols,
    logical: &str,
) -> (Symbols, TypeTable, Vec<Diagnostic>) {
    let mut a = Analyzer {
        symbols: Symbols::default(),
        external,
        diags: Vec::new(),
        logical,
    };
    a.collect(module);
    // `Result` 是语言级类型：`Ok` / `Err` 与 `?` 都认它，不写 `use` 也要在。
    //
    // 外部表里已经有（`std.result` 导出了它）就用那一份：**一个类型只能有
    // 一份 descriptor**，两边各注入一份会让 `Result::Ok(1)` 与 `Ok(1)` 造出
    // 两种 `type_id`，`match` 的分支全部落空。
    if !a.symbols.enums.contains_key("Result") && !external.enums.contains_key("Result") {
        a.symbols
            .enums
            .insert("Result".to_string(), EnumInfo::builtin_result(Span::empty()));
    }
    a.check_alias_cycles();
    a.check_import_conflicts();
    a.check_field_types(module);
    a.check_impls();
    // 类型推导必须等符号表齐了再跑：它要查 struct 字段与函数签名
    let mut impls = external.impls.clone();
    for i in &a.symbols.impls {
        let pair = (i.trait_name.clone(), i.target.clone());
        if !impls.contains(&pair) {
            impls.push(pair);
        }
    }
    // 没有任何依赖模块时 impl 表天然完备（单文件）；有依赖且加载失败才不可信
    let complete = external.assume_complete || external.modules.is_empty();
    let known = known_types(&a.symbols, external);
    // 类型名 / 函数名的全名用 `::` 连接（`a.b` → `a::b`），和源码写法一致；
    // 模块逻辑名本身仍是点分隔的（ADR-078）。
    let full = logical.replace('.', "::");
    let (types, tdiags, consts) = types::infer_module(
        &full, module, &a.symbols, &impls, complete, &known, external,
    );
    for (name, info) in consts {
        a.symbols.consts.insert(name, info);
    }
    a.diags.extend(tdiags);
    (a.symbols, types, a.diags)
}

/// 只收集符号，不做任何检查与推导。
///
/// 图构建阶段只需要"这个模块导出了什么名字"（`analyze_all` 之后会重跑一遍
/// 完整的 `analyze_parts` 覆盖它），所以那里没必要把整条推导链跑一遍再把结果丢掉。
/// 这是纯性能入口：结果除了 `Symbols` 之外什么都没有。
pub fn symbols_only(module: &Module, external: &ExternalSymbols, logical: &str) -> Symbols {
    let mut a = Analyzer {
        symbols: Symbols::default(),
        external,
        diags: Vec::new(),
        logical,
    };
    a.collect(module);
    // `Result` 的注入规则与 `analyze_parts` 保持一致：一个类型只能有一份 descriptor
    if !a.symbols.enums.contains_key("Result") && !external.enums.contains_key("Result") {
        a.symbols
            .enums
            .insert("Result".to_string(), EnumInfo::builtin_result(Span::empty()));
    }
    a.symbols
}

/// 一步到底：源码 → 分析结果（语法错误也会进诊断）。
pub fn analyze_source(src: &str) -> AnalyzedProgram {
    analyze_source_with(src, &ExternalSymbols::default())
}

pub fn analyze_source_with(src: &str, external: &ExternalSymbols) -> AnalyzedProgram {
    let (module, mut bag) = rua_syntax::parse_source(src);
    let out = analyze_with(module, external);
    bag.extend(out.diagnostics.iter().cloned());
    AnalyzedProgram {
        diagnostics: bag.into_items(),
        ..out
    }
}

struct Analyzer<'a> {
    symbols: Symbols,
    external: &'a ExternalSymbols,
    diags: Vec<Diagnostic>,
    /// 当前模块的逻辑名（ADR-078）：`self::` / `super::` / `crate::` 的归一化要用。
    logical: &'a str,
}

impl Analyzer<'_> {
    fn error(&mut self, msg: impl Into<String>, span: Span) {
        self.diags.push(Diagnostic::error(msg, span));
    }

    fn error_note(&mut self, msg: impl Into<String>, span: Span, note: &str) {
        self.diags
            .push(Diagnostic::error(msg, span).with_note(note));
    }

    // ------------------------------------------------------------ 收集

    /// 判定一条 `use` 到底在绑什么。
    ///
    /// * 有花括号列表 → `path` 是模块，列表是项
    /// * 无列表且整条路径是一个**已加载模块** → 绑模块名（`use a::b;` 里的 b 是模块）
    /// * 无列表且整条路径不是模块 → 最后一段是项（`use a::Shape;`）
    ///
    /// 后两种必须靠模块表区分，语法层做不到 —— 这也正是"同名模块 / 同名项"的歧义来源，
    /// 规定"模块优先"，写项的时候自然是多数情况。
    fn resolve_use(
        &self,
        u: &rua_syntax::ast::UseDecl,
    ) -> (Vec<String>, Vec<(String, String)>, bool) {
        let root = self.external.root.as_str();
        let (base, used) = crate::types::split_module_prefix(&u.path, self.logical, root);
        let rest = &u.path[used..];
        let segs = |m: &str| -> Vec<String> { m.split('.').map(String::from).collect() };

        // `use std;` —— 内建命名空间本身，没有可加载的源码
        if used == 0 && rest.len() == 1 && rest[0] == "std" {
            return (vec!["std".to_string()], Vec::new(), true);
        }

        if let Some(items) = &u.items {
            let names = items
                .iter()
                .map(|i| {
                    (
                        i.alias.clone().unwrap_or_else(|| i.name.clone()),
                        i.name.clone(),
                    )
                })
                .collect();
            let m = crate::types::join_module(&base, rest, root);
            let m = if m.is_empty() { root.to_string() } else { m };
            return (segs(&m), names, false);
        }

        // `external.modules` 里的键是**逻辑名**（`std.math`，点分隔），不是
        // 源码里那段 `::`。以前拿 `std::math` 去比，永远不中 —— 于是
        // `use std::math;` 被当成"从 `std` 里引入一个叫 `math` 的项"，
        // 绑出来的 `math` 既不是模块也不是函数，`math::sqrt` 就成了未知函数。
        let full = crate::types::join_module(&base, rest, root);
        let full = if full.is_empty() { root.to_string() } else { full };
        if self.external.modules.contains(&full) {
            return (segs(&full), Vec::new(), true);
        }
        // 存在但穿不过去（`mod b` 没写 `pub`）：仍按模块返回，让
        // `check_module_reachable` 报"是私有的"而不是"模块里没这个名字"。
        if self.external.private_modules.contains(&full) {
            return (segs(&full), Vec::new(), true);
        }

        // 叶子是项：模块部分是"去掉最后一段"，没有最后一段就取基线/根
        let module = if rest.len() > 1 {
            let m = crate::types::join_module(&base, &rest[..rest.len() - 1], root);
            if m.is_empty() { root.to_string() } else { m }
        } else if base.is_empty() {
            root.to_string()
        } else {
            base
        };
        let leaf = rest.last().cloned().unwrap_or_default();
        let bound = u.alias.clone().unwrap_or_else(|| leaf.clone());
        (segs(&module), vec![(bound, leaf)], false)
    }

    /// `use self::*;` / `use super::*;` / `use crate::*;`（ADR-078 补遗）。
    ///
    /// 祖先的项本来就已经裸名可见（子可见父私有），所以这条**不是**为了导名字，
    /// 是为了另外两件事：
    ///
    /// 1. 把那个模块的**子树**并进来 —— `use super::*;` 之后写 `c::f()` 要能落到
    ///    `a.c::f`（子树由 `graph` 在合并外部表时负责，这里只管登记依赖）；
    /// 2. 子模块名本身绑成别名 —— 有了 `c → a.c` 这条，"`c::f` 里的 `c` 是模块"
    ///    才成立（emit 的 `aliases` 也用同一份）。
    fn collect_glob(&mut self, u: &rua_syntax::ast::UseDecl) {
        let root = self.external.root.as_str();
        let (base, _) = crate::types::split_module_prefix(&u.path, self.logical, root);
        let logical = if base.is_empty() {
            root.to_string()
        } else {
            base
        };

        let mut names: Vec<(String, String)> = Vec::new();
        if let Some(face) = self.external.exports.get(&logical) {
            for n in face.names.iter().chain(face.private.iter()) {
                names.push((n.clone(), n.clone()));
            }
        }
        names.sort();
        names.dedup();
        self.symbols.imports.push(Import {
            module: logical.split('.').map(String::from).collect(),
            names,
            binds_module: false,
            glob: true,
            span: u.span,
        });

        let depth = logical.split('.').count();
        let mut kids: Vec<String> = self
            .external
            .modules
            .iter()
            .filter(|m| {
                if logical == root {
                    // 根模块的子模块直接挂在 crate 根下（`a`，不是 `main.a`）
                    !m.contains('.')
                } else {
                    m.starts_with(&format!("{logical}.")) && m.split('.').count() == depth + 1
                }
            })
            .cloned()
            .collect();
        kids.sort();
        for k in kids {
            self.symbols.imports.push(Import {
                module: k.split('.').map(String::from).collect(),
                names: Vec::new(),
                binds_module: true,
                glob: true,
                span: u.span,
            });
        }
    }

    /// 这条 `use` 路径上的每一段模块都"穿得过去"吗（`pub mod` 链，ADR-078 补遗）。
    ///
    /// `mod b` 没写 `pub` 时 `a.b` 只在 `a` 的子树里可见；外面 `use a::b::f;`
    /// 要报"模块私有"而不是"模块里没有 f" —— 一个补 `pub`，一个改拼写。
    fn check_module_reachable(&mut self, u: &rua_syntax::ast::UseDecl, module: &[String]) -> bool {
        let mut prefix = String::new();
        for (i, s) in module.iter().enumerate() {
            if i > 0 {
                prefix.push('.');
            }
            prefix.push_str(s);
            if self.external.private_modules.contains(&prefix) {
                self.error_note(
                    format!("module `{prefix}` is private (`mod {s}` has no `pub`)"),
                    u.span,
                    "to use it across modules, declare it as `pub mod`",
                );
                return false;
            }
        }
        true
    }

    /// `use` 处就把问题说清：名字不存在，还是存在但私有。
    ///
    /// 两件事都只能在"该模块确实加载成功"时判断 —— 没加载成功时，缺的名字可能
    /// 只是还没读到（那时的诊断由模块图的"未找到"负责）。
    fn check_use_exists(
        &mut self,
        u: &rua_syntax::ast::UseDecl,
        module: &[String],
        names: &[(String, String)],
    ) {
        let logical = module.join(".");
        let Some(face) = self.external.exports.get(&logical) else {
            return;
        };
        let from = module.join("::");

        for (_, orig) in names {
            if face.names.contains(orig) {
                continue;
            }
            if face.private.contains(orig) {
                self.error(
                    format!("`{from}::{orig}` is private (its definition has no `pub`)"),
                    u.span,
                );
            } else {
                self.error_note(
                    format!("module `{logical}` has no `{orig}`"),
                    u.span,
                    "check the spelling; only `pub` declarations are visible across modules",
                );
            }
        }
    }

    /// `use` 的绑定名要参与本模块的冲突检查。
    ///
    /// `use a::foo;` 是**把 `foo` 搬进本模块的命名空间**，所以它和本地 `fn foo`
    /// 抢的是同一个位置。之前只查了"对方模块里有没有这个名字"，没查"我这边有没有
    /// 被占" —— 后果是 analysis 按本地函数理解、emit 却让 imports 覆盖本地，
    /// 编出来的代码和检查时的结论相反（实测 `use a::foo` + `fn foo` 输出 a 的）。
    fn check_import_conflicts(&mut self) {
        let mut seen: HashMap<String, Span> = HashMap::new();
        let mut out: Vec<(String, Span, &'static str)> = Vec::new();
        for imp in &self.symbols.imports {
            if imp.glob {
                continue; // globs fill in blanks and never take an existing name (see `Import::glob`)
            }
            for (local, _) in &imp.names {
                if let Some(kind) = self.local_kind(local) {
                    out.push((local.clone(), imp.span, kind));
                } else if seen.insert(local.clone(), imp.span).is_some() {
                    out.push((local.clone(), imp.span, "another `use`"));
                }
            }
        }
        for (name, span, kind) in out {
            self.error(
                format!("`{name}` is already taken by {kind}, so `use` cannot bind it again (rename it with `as`)"),
                span,
            );
        }
    }

    /// 本模块里这个名字已经被什么占了（`use` 冲突检查用）。
    fn local_kind(&self, name: &str) -> Option<&'static str> {
        // 注入的 `Result` 是语言级名字，不是本模块的声明：`use std::result::Result;`
        // 再绑一次是幂等的（用户可能为了让来源显式而写）。注入的那份 span
        // 是空的，用户自己声明的一定有真 span。
        if name == "Result"
            && self
                .symbols
                .enums
                .get(name)
                .is_some_and(|e| e.span.start == 0 && e.span.end == 0)
        {
            return None;
        }
        if self.symbols.structs.contains_key(name) {
            Some(" struct ")
        } else if self.symbols.enums.contains_key(name) {
            Some(" enum ")
        } else if self.symbols.traits.contains_key(name) {
            Some(" trait ")
        } else if self.symbols.aliases.contains_key(name) {
            Some("a type alias")
        } else if self.symbols.functions.contains_key(name) {
            Some("a function")
        } else if self.symbols.consts.contains_key(name) {
            Some("a constant")
        } else {
            None
        }
    }

    fn collect(&mut self, module: &Module) {
        for item in &module.items {
            match item {
                Item::Use(u) => {
                    if u.glob {
                        self.collect_glob(u);
                        continue;
                    }
                    let (module, names, binds_module) = self.resolve_use(u);
                    if !self.check_module_reachable(u, &module) {
                        continue;
                    }
                    self.check_use_exists(u, &module, &names);
                    self.symbols.imports.push(Import {
                        module,
                        names,
                        binds_module,
                        glob: false,
                        span: u.span,
                    });
                }
                Item::Fn(f) => self.collect_fn(f),
                Item::Struct(s) => {
                    if !self.declare_type_name(&s.name, s.span) {
                        continue;
                    }
                    let mut fields: Vec<FieldInfo> = Vec::new();
                    for f in &s.fields {
                        if fields.iter().any(|x| x.name == f.name) {
                            self.error(
                                format!("struct `{}` redefines field `{}`", s.name, f.name),
                                f.span,
                            );
                        }
                        fields.push(FieldInfo {
                            name: f.name.clone(),
                            ty: f.ty.clone(),
                            span: f.span,
                        });
                    }
                    self.symbols.structs.insert(
                        s.name.clone(),
                        StructInfo {
                            fields,
                            span: s.span,
                        },
                    );
                    if s.is_pub {
                        self.symbols.pub_names.insert(s.name.clone());
                    }
                }
                Item::Enum(e) => {
                    if !self.declare_type_name(&e.name, e.span) {
                        continue;
                    }
                    let mut variants: Vec<VariantInfo> = Vec::new();
                    for v in &e.variants {
                        if variants.iter().any(|x| x.name == v.name) {
                            self.error(
                                format!("enum `{}` redefines variant `{}`", e.name, v.name),
                                v.span,
                            );
                        }
                        let shape = match &v.kind {
                            VariantKind::Unit => VariantShape::Unit,
                            VariantKind::Tuple(tys) => VariantShape::Tuple(tys.clone()),
                            VariantKind::Struct(fields) => {
                                let mut seen: Vec<&str> = Vec::new();
                                for f in fields {
                                    if seen.contains(&f.name.as_str()) {
                                        self.error(
                                            format!(
                                                "enum `{}` variant `{}` redefines field `{}`",
                                                e.name, v.name, f.name
                                            ),
                                            f.span,
                                        );
                                    }
                                    seen.push(&f.name);
                                }
                                VariantShape::Struct(
                                    fields
                                        .iter()
                                        .map(|f| (f.name.clone(), f.ty.clone()))
                                        .collect(),
                                )
                            }
                        };
                        variants.push(VariantInfo {
                            name: v.name.clone(),
                            // 声明顺序即 `$tag`：重排变体等于改 ABI
                            tag: variants.len() as u32,
                            shape,
                            span: v.span,
                        });
                    }
                    self.symbols.enums.insert(
                        e.name.clone(),
                        EnumInfo {
                            variants,
                            span: e.span,
                        },
                    );
                    if e.is_pub {
                        self.symbols.pub_names.insert(e.name.clone());
                    }
                }
                Item::Trait(t) => self.collect_trait(t),
                Item::Impl(i) => self.collect_impl(i),
                Item::TypeAlias(t) => self.collect_type_alias(t),
                Item::Const(c) => self.collect_const(c),
                // 子模块的项由它自己的模块节点收集（`Item::Mod` 这里只是空壳），
                // 否则同一份源码会在父模块里再登记一遍（ADR-078）。
                Item::Mod(_) => {}
            }
        }
    }

    fn collect_fn(&mut self, f: &FnDecl) {
        if self.symbols.functions.contains_key(&f.name) {
            self.error(format!("function `{}` is defined twice", f.name), f.span);
            return;
        }
        if self.symbols.consts.contains_key(&f.name) {
            self.error(
                format!(
                    "`{}` is already declared as a constant; functions and constants share the value namespace",
                    f.name
                ),
                f.span,
            );
            return;
        }
        let sig = FnSig {
            params: params_of(&f.params),
            ret: f.ret.clone(),
            has_body: f.body.is_some(),
            is_async: f.is_async,
            span: f.span,
        };
        self.symbols.functions.insert(f.name.clone(), sig);
        if f.is_pub {
            self.symbols.pub_names.insert(f.name.clone());
        }
        self.check_fn_body(f);
    }

    /// 收集一条顶层 `const` 声明。值在类型推导阶段统一求值
    /// （那时类型别名、外部常量和跨模块导入都齐了）。
    fn collect_const(&mut self, c: &rua_syntax::ast::ConstDecl) {
        if self.symbols.consts.contains_key(&c.name) {
            self.error(format!("constant `{}` is defined twice", c.name), c.span);
            return;
        }
        if self.symbols.functions.contains_key(&c.name) {
            self.error(
                format!(
                    "`{}` is already declared as a function; functions and constants share the value namespace",
                    c.name
                ),
                c.span,
            );
            return;
        }
        self.symbols.consts.insert(
            c.name.clone(),
            ConstInfo {
                ty: TyRef::unannotated(),
                value: None,
                span: c.span,
            },
        );
        if c.is_pub {
            self.symbols.pub_names.insert(c.name.clone());
        }
    }

    /// 类型名空间：`struct` / `enum` / `trait` / `type` 四者互斥。
    ///
    /// 只查、不登记 —— 具体的表由调用方插入。撞名时返回 `false`，调用方跳过
    /// 插入：保留第一次定义，后面的引用退回"未知名不猜"，不再级联报错。
    ///
    /// 函数名不在这里：`fn` 和类型分属两个名字空间（`struct Foo` 与 `fn Foo`
    /// 共存不冲突，语法位置本身就能区分）。
    fn declare_type_name(&mut self, name: &str, span: Span) -> bool {
        let prev = if self.symbols.structs.contains_key(name) {
            Some("struct")
        } else if self.symbols.enums.contains_key(name) {
            Some("enum")
        } else if self.symbols.traits.contains_key(name) {
            Some("trait")
        } else if self.symbols.aliases.contains_key(name) {
            Some("a type alias")
        } else {
            None
        };
        match prev {
            Some(kind) => {
                self.error(
                    format!("`{name}` is defined twice: a {kind} with this name already exists"),
                    span,
                );
                false
            }
            None => true,
        }
    }

    /// 函数体内的本地检查。
    ///
    /// 两件事：参数重名；**返回值缺失**（Rust 式隐式返回的配套检查，见设计文档 §2.8）。
    fn check_fn_body(&mut self, f: &FnDecl) {
        let mut seen: Vec<&str> = Vec::new();
        for p in &f.params {
            if seen.contains(&p.name.as_str()) {
                self.error(
                    format!("function `{}` has a duplicate parameter `{}`", f.name, p.name),
                    p.span,
                );
            }
            seen.push(&p.name);
        }
        self.check_returns(f);
    }

    /// 声明了非 `None` 返回类型的函数，必须有一条能产出值的出口。
    ///
    /// 判定故意**保守**：只要末尾是块状表达式（`if` / `match` / `{ }`），就认为
    /// 它可能产出值，放行。宁可漏报也不假报 —— 精确的"所有路径都返回"要靠
    /// 控制流分析，放在 M2 的类型检查里做。
    fn check_returns(&mut self, f: &FnDecl) {
        let wants_value = match &f.ret {
            Some(t) => t.name != "None",
            None => false,
        };
        if !wants_value {
            return;
        }
        let Some(body) = &f.body else { return };
        let ret_name = f.ret.as_ref().map(|t| t.name.as_str()).unwrap_or("");

        if body.stmts.is_empty() {
            self.diags.push(
                Diagnostic::error(
                    format!("function `{}` declares `{ret_name}` but its body is empty", f.name),
                    body.span,
                )
                .with_note("write an expression at the end, or use `return`"),
            );
            return;
        }

        // 有显式 return 就放行（可能不是所有路径都覆盖，那是运行期的事）
        let has_return = body.stmts.iter().any(stmt_has_early_return);
        if has_return {
            return;
        }

        match body.stmts.last() {
            // 末尾是 `let`：一定不产出值
            Some(Stmt::Let(l)) => {
                let span = l.span;
                self.diags.push(
                    Diagnostic::error(
                        format!("function `{}` is missing a return value (the body ends with a `let` statement)", f.name),
                        span,
                    )
                    .with_note("drop the trailing `;` so the last expression is the return value, or write `return` explicitly"),
                );
            }
            // 末尾是值语句：有分号 → 值被丢弃 → 缺返回；无分号 → 是块的值，放行
            Some(Stmt::Value { semi, .. }) => {
                if *semi {
                    let span = body.stmts.last().map(|s| s.span()).unwrap_or(body.span);
                    self.diags.push(
                        Diagnostic::error(
                            format!("function `{}` is missing a return value (the trailing expression ends with `;`)", f.name),
                            span,
                        )
                        .with_note("drop the trailing `;` so the value is returned, or write `return` explicitly"),
                    );
                }
            }
            None => {}
        }
    }

    fn collect_trait(&mut self, t: &TraitDecl) {
        if !self.declare_type_name(&t.name, t.span) {
            return;
        }
        let mut methods: Vec<MethodSig> = Vec::new();
        for m in &t.methods {
            if methods.iter().any(|x| x.name == m.name) {
                self.error(
                    format!("trait `{}` declares method `{}` twice", t.name, m.name),
                    m.span,
                );
            }
            methods.push(MethodSig::of_trait_method(m));
        }
        self.symbols.traits.insert(
            t.name.clone(),
            TraitInfo {
                methods,
                supers: t.supers.clone(),
                builtin: false,
                span: t.span,
            },
        );
        if t.is_pub {
            self.symbols.pub_names.insert(t.name.clone());
        }
    }

    /// `type A = B;` —— 只登记，展开发生在使用点（别名可指向还没收集完的类型）。
    fn collect_type_alias(&mut self, t: &rua_syntax::ast::TypeAliasDecl) {
        // 类型名字空间是共享的：struct / enum / trait / 别名 四者互斥。
        // 同名会让 `from_name` 有歧义 —— 到底该展开成哪个，没有正确答案。
        if !self.declare_type_name(&t.name, t.span) {
            return;
        }
        self.symbols.aliases.insert(
            t.name.clone(),
            TypeAliasInfo {
                ty: t.ty.clone(),
                span: t.span,
            },
        );
        if t.is_pub {
            self.symbols.pub_names.insert(t.name.clone());
        }
    }

    /// 别名环：`type A = B; type B = A;`。展开会无限递归，必须在收集后立刻拦下。    ///
    /// 每个环上只报一次（取名字字典序最小的那个起点），否则一个 `A ↔ B`
    /// 会报两条内容相同的错。
    fn check_alias_cycles(&mut self) {
        let mut names: Vec<String> = self.symbols.aliases.keys().cloned().collect();
        names.sort();
        for start in names {
            let mut cur: String = start.clone();
            let mut seen: Vec<String> = Vec::new();
            loop {
                // 先取快照再判断：`self.error` 要 `&mut self`，
                // 不能一边持有别名表的 `&` 引用一边报错
                let (next, span) = {
                    let Some(info) = self.symbols.aliases.get(&cur) else {
                        break;
                    };
                    (info.ty.name.clone(), info.span)
                };
                // 走一圈回到起点 → 这个环归**环上字典序最小**的那个名字所有，
                // 否则 `A ↔ B` 会从两个起点各报一次，内容完全一样
                if next == start {
                    let ring = std::iter::once(&start).chain(seen.iter());
                    if ring.min() == Some(&start) && !seen.is_empty() {
                        self.error(
                            format!("type alias `{start}` is defined in a cycle ({})", seen.join(" → ")),
                            span,
                        );
                    }
                    break;
                }
                if seen.iter().any(|s| s == &next) {
                    // 撞进了别的环，交给那个环负责
                    break;
                }
                if !self.symbols.aliases.contains_key(&next) {
                    break;
                }
                seen.push(next.clone());
                cur = next;
            }
        }
    }

    /// struct 字段类型里的名字检查。
    ///
    /// 放在收集之后做：字段可以引用后面才定义的别名或类型，收集期查会假报。
    fn check_field_types(&mut self, module: &Module) {
        let known = known_types(&self.symbols, self.external);
        let mut out = Vec::new();
        for item in &module.items {
            if let Item::Struct(s) = item {
                for f in &s.fields {
                    check_type_ref(&known, &f.ty, &mut out);
                }
            }
        }
        self.diags.extend(out);
    }

    fn collect_impl(&mut self, i: &ImplDecl) {
        // 同一模块里 `impl Trait for T` 只能写一次（固有方法 `impl T` 同理）。
        // 块内的方法重名由 `check_duplicate_methods` 查，这里不重复报。
        //
        // 比较用末段名：`mod a { impl P {} }` 展平后 target 是 `a::P`，
        // 与 `impl P` 指向同一个类型 —— 直接比完整字符串会漏。
        let target = short_name(&i.target).to_string();
        let tr = i.trait_name.as_deref().map(short_name);

        // `impl int { ... }`：内建类型没有 descriptor，方法挂不上去。
        // 放行的话脚本能过检查、运行期报"没有方法" —— 假通过比直接报错难查，
        // 所以在收集阶段就拦掉，并指明唯一正路（宿主宏）。
        if !matches!(Ty::from_name(&target), Ty::Named(_)) {
            self.error(
                format!(
                    "`{target}` is a builtin type, so scripts cannot `impl` it: methods on builtin types must be attached by the host via `#[rua::func(method = \"{target}.method_name\")]`"
                ),
                i.span,
            );
            // 仍然登记：否则方法体里每个 `self` 都推不出类型，一串级联错
            // （"返回值类型未知…要写 as int"）会盖住真正的那条。
            self.symbols.impls.push(ImplInfo {
                trait_name: i.trait_name.clone(),
                target: i.target.clone(),
                methods: i.fns.iter().map(MethodSig::of).collect(),
                span: i.span,
            });
            return;
        }
        let dup = self.symbols.impls.iter().any(|p| {
            short_name(&p.target) == target.as_str()
                && p.trait_name.as_deref().map(short_name) == tr
        });
        if dup {
            let what = match tr {
                Some(t) => format!("impl {t} for {target}"),
                None => format!("impl {target}"),
            };
            self.error(format!("`{what}` is defined twice: it may appear only once per module"), i.span);
            return;
        }

        let methods: Vec<MethodSig> = i.fns.iter().map(MethodSig::of).collect();
        self.symbols.impls.push(ImplInfo {
            trait_name: i.trait_name.clone(),
            target: i.target.clone(),
            methods,
            span: i.span,
        });
        // 方法体的返回值检查与普通函数一致
        for f in &i.fns {
            self.check_returns(f);
        }
    }

    // ------------------------------------------------------------ 检查

    fn check_impls(&mut self) {
        let impls = self.symbols.impls.len();
        for idx in 0..impls {
            self.check_one_impl(idx);
        }
    }

    fn check_one_impl(&mut self, idx: usize) {
        let (trait_name, target, methods, span) = {
            let i = &self.symbols.impls[idx];
            (
                i.trait_name.clone(),
                i.target.clone(),
                i.methods.clone(),
                i.span,
            )
        };

        // 目标类型必须存在；导入的名字放行（跨模块类型 M2 才查）
        if !self.is_known_type(&target) && !self.is_imported(short_name(&target)) {
            if self.external.private.contains(short_name(&target)) {
                let msg = format!("type `{target}` is private in the module that defines it");
                self.error_note(msg, span, "items are private by default: add `pub` at the declaration to use them across modules");
            } else {
                self.error(format!("impl target type `{target}` is undefined"), span);
            }
        }

        let Some(tname) = trait_name else {
            // 固有 impl：只查方法名重复
            self.check_duplicate_methods(&methods, &target, span);
            return;
        };

        // 同一 trait 对同一类型的重复 impl 在 `collect_impl` 里就拦下了：
        // 那里用末段名比较，mod 展平后的 `a::P` 与 `P` 也算同一个。
        self.check_duplicate_methods(&methods, &target, span);

        // 固有方法与 trait 方法同名：运行期 trait 版胜出，inherent 版静默失效。
        // Rust 是 inherent 优先，Rua 干脆报错 —— 不猜（ADR-027）。
        for m in &methods {
            let clash = self.symbols.impls.iter().any(|other| {
                other.trait_name.is_none()
                    && short_name(&other.target) == short_name(&target)
                    && other.methods.iter().any(|x| x.name == m.name)
            });
            if clash {
                self.error_note(
                    format!(
                        "inherent method `{}` on `{target}` shares its name with a method of trait `{tname}`",
                        m.name
                    ),
                    span,
                    "rename one of them, or drop the inherent one — at runtime the trait version wins",
                );
            }
        }

        // 内建类型不能实现 trait：`impl X for int` 以前语法能写、编译能过，
        // 但 `has` / `as` 一定在运行期失败 —— 静默无效比报错更难查（ADR-027）。
        if is_builtin_type(short_name(&target)) {
            self.error_note(
                format!("builtin type `{target}` cannot implement a trait"),
                span,
                "traits only apply to structs; use plain functions to extend builtin types",
            );
            return;
        }

        // 外部 trait 拿不到声明 → 按外部表的完备程度决定报 warning 还是 error
        let Some(tinfo) = self.lookup_trait(&tname) else {
            if self.is_imported(short_name(&tname)) && !self.external.assume_complete {
                self.diags.push(
                    Diagnostic::warning(
                        format!("cannot confirm the declaration of trait `{tname}`, skipping method checks"),
                        span,
                    )
                    .with_note("the name comes from a `use`, but that module did not load")
                    .with_note("a host-bound trait must be registered by the host with `declare_trait` before checks can see it"),
                );
            } else if self.external.private.contains(short_name(&tname)) {
                let msg = format!("trait `{tname}` is private in the module that defines it");
                self.error_note(msg, span, "items are private by default: add `pub` at the declaration to use them across modules");
            } else {
                self.error(
                    format!("trait `{tname}` is undefined (neither declared here nor registered by the host)"),
                    span,
                );
            }
            return;
        };

        // 超 trait：`impl A for X` 也要求 X 实现 A 的每个 super。
        //
        // 纯静态约束 —— 运行期 `has` / `as` / 方法调用都只按方法名走，`any`
        // 值更是不做检查。所以漏了不会在运行期炸，只会让"看起来实现了 A"的
        // 断言失效，这类静默只能在编译期报。两个 impl 表都查：本模块的
        // `symbols.impls` 和宿主/跨模块的 `external.impls`。
        let short_target = short_name(&target);
        for sup in &tinfo.supers {
            // super 自己没声明过就别在这儿重报 —— `impl {sup} for ..` 那边会先说
            if self.lookup_trait(sup).is_none() {
                continue;
            }
            let implemented = self.symbols.impls.iter().any(|i| {
                i.trait_name.as_deref() == Some(sup.as_str())
                    && short_name(&i.target) == short_target
            }) || self.external.impls.iter().any(|(tr, tg)| {
                tr.as_deref() == Some(sup.as_str()) && short_name(tg) == short_target
            });
            if !implemented {
                self.error_note(
                    format!("`impl {tname} for {target}` requires `{target}` to implement `{sup}` too"),
                    span,
                    &format!("add an `impl {sup} for {target}` — `{tname}` declares that supertrait"),
                );
            }
        }

        // trait 的方法必须全部实现，且签名一致
        for decl in &tinfo.methods {
            match methods.iter().find(|m| m.name == decl.name) {
                None => self.error(
                    format!("`impl {tname} for {target}` is missing method `{}`", decl.name),
                    span,
                ),
                Some(actual) => {
                    // `self` 不一致单独报：这条错了，"参数个数不符"的提示会把人带偏
                    if actual.has_self != decl.has_self {
                        let how = if decl.has_self {
                            "the trait declares a method (with `self`), the impl has none"
                        } else {
                            "the trait declares an associated function (no `self`), but the impl has one"
                        };
                        self.error_note(
                            format!("`{}` has an inconsistent receiver: {how}", decl.name),
                            span,
                            if decl.has_self {
                                "add `self` as the first parameter"
                            } else {
                                "remove the first `self` parameter"
                            },
                        );
                        continue;
                    }
                    if actual.arity != decl.arity {
                        self.error(
                            format!(
                                "`{}` has the wrong parameter count: the trait declares {}, the impl has {}",
                                decl.name, decl.arity, actual.arity
                            ),
                            span,
                        );
                    } else {
                        // 参数与返回类型：trait 声明是契约，实现必须对得上。
                        // `any` / 未标注一律放行 —— 半强类型的约定是"标了才管"，
                        // 实现比声明写得更宽是允许的，写得更窄不行（会在运行期炸）。
                        let mut bad: Vec<String> = Vec::new();
                        {
                            let al = &self.symbols.aliases;
                            for (i, (w, g)) in
                                decl.params.iter().zip(actual.params.iter()).enumerate()
                            {
                                let (Some(w), Some(g)) = (w, g) else { continue };
                                let w = TyRef::resolve(w, al);
                                let g = TyRef::resolve(g, al);
                                if w.is_dynamic() || g.is_dynamic() || w.ty == g.ty {
                                    continue;
                                }
                                bad.push(format!(
                                    "`{}` parameter {} has the wrong type: the trait declares `{}`, the impl has `{}`",
                                    decl.name,
                                    i + 1,
                                    w.ty.display(),
                                    g.ty.display()
                                ));
                            }
                            if let (Some(w), Some(g)) = (decl.ret.as_ref(), actual.ret.as_ref()) {
                                let w = TyRef::resolve(w, al);
                                let g = TyRef::resolve(g, al);
                                if !(w.is_dynamic() || g.is_dynamic() || w.ty == g.ty) {
                                    bad.push(format!(
                                        "`{}` has a mismatched return type: the trait declares `{}`, the impl has `{}`",
                                        decl.name,
                                        w.ty.display(),
                                        g.ty.display()
                                    ));
                                }
                            }
                        }
                        for m in bad {
                            self.error_note(
                                m,
                                span,
                                "a trait declaration is a contract: the impl must match the types, or widen them to `any`",
                            );
                        }
                    }
                }
            }
        }

        // 实现里多出来的方法：不在 trait 声明中
        for actual in &methods {
            if !tinfo.methods.iter().any(|m| m.name == actual.name) {
                self.error(format!("`{tname}` declares no method `{}`", actual.name), span);
            }
        }
    }

    fn check_duplicate_methods(&mut self, methods: &[MethodSig], target: &str, span: Span) {
        let mut seen: Vec<&str> = Vec::new();
        for m in methods {
            if seen.contains(&m.name.as_str()) {
                self.error(format!("method `{}` on `{target}` is implemented twice", m.name), span);
            }
            seen.push(&m.name);
        }
    }

    fn is_known_type(&self, name: &str) -> bool {
        let short = short_name(name);
        // 完整名与末段名都认：`mod geo { struct Point }` 展平后结构体注册成
        // `geo::Point`，而 `impl Point` 里写的是末段。两者都要能查到。
        if is_builtin_type(short)
            || self.symbols.structs.contains_key(short)
            || self.symbols.structs.contains_key(name)
            || self.symbols.enums.contains_key(short)
            || self.symbols.enums.contains_key(name)
        {
            return true;
        }
        self.external_visible(name)
            && self
                .external_name(short, name)
                .is_some_and(|orig| {
                    self.external.structs.contains_key(&orig)
                        // 句柄也是已知类型：脚本能把它当参数 / 返回值标注，
                        // 只是造不出来（那要宿主给的关联函数）。
                        || self.external.handles.contains(&orig)
                })
    }

    /// 名字是否被显式引入（`use a::Shape`，或 `use a;` 之后写 `a::Shape`）。
    fn is_imported(&self, name: &str) -> bool {
        self.symbols
            .imports
            .iter()
            .any(|i| i.names.iter().any(|(local, _)| local == name))
    }

    /// 本地写法 → 模块里的原名。
    ///
    /// * prelude 的名字原样返回
    /// * `use a::Shape as Form` → `Form` 映射到 `a::Shape`（带限定，宿主表里是那个键）
    /// * `use a;` + `a::Shape` → 限定名本身
    fn external_name(&self, local: &str, full: &str) -> Option<String> {
        if self.external.prelude.contains(local) {
            return Some(local.to_string());
        }
        if let Some((module, orig)) = self
            .symbols
            .imports
            .iter()
            .find_map(|i| i.names.iter().find(|(l, _)| l == local).map(|(_, o)| (&i.module, o)))
        {
            // 拼上模块路径：`use demo::Codec;` 的 `orig` 只有末段，而宿主表里
            // 那条键是 `demo::Codec` —— 不拼就永远查不到。
            if module.is_empty() {
                return Some(orig.clone());
            }
            return Some(format!("{}::{orig}", module.join("::")));
        }
        if self.qualifier_bound(full) {
            // 限定名自带出处（`use demo;` 之后写 `demo::Codec`）：查表要用全名。
            // 返回末段的话，宿主表里那条键是 `demo::Codec`，永远查不到。
            return Some(full.to_string());
        }
        None
    }

    /// 外部名字的可见性判定 —— 三种来源，缺一不可：
    ///
    /// 1. 宿主 prelude：无需 `use` 即可见（它就是"预先加载好的声明"）
    /// 2. `use a::Shape;`：按名引入
    /// 3. `use a;` 之后写 `a::Shape`：限定名自带出处，等价于已引入
    fn external_visible(&self, name: &str) -> bool {
        let short = short_name(name);
        self.is_imported(short)
            || self.external.prelude.contains(short)
            || self.qualifier_bound(name)
    }

    /// `a::Shape` 里的 `a` 是否被 `use a;` 绑定过。
    fn qualifier_bound(&self, name: &str) -> bool {
        let Some((prefix, _)) = name.rsplit_once("::") else {
            return false;
        };
        self.symbols
            .imports
            .iter()
            .any(|i| i.binds_module && i.module.join("::") == prefix)
    }

    fn lookup_trait(&self, name: &str) -> Option<TraitInfo> {
        let short = short_name(name);
        if let Some(t) = self.symbols.traits.get(short) {
            return Some(TraitInfo {
                methods: t.methods.clone(),
                supers: t.supers.clone(),
                builtin: false,
                span: t.span,
            });
        }
        // 内建 trait（Display / Add / ...）始终可见，不需要 use
        if let Some(t) = builtin_trait(short) {
            return Some(t);
        }
        if self.external_visible(name) {
            if let Some(orig) = self.external_name(short, name) {
                if let Some(t) = self.external.traits.get(&orig) {
                    return Some(t.clone());
                }
            }
        }
        None
    }
}

fn params_of(params: &[rua_syntax::Param]) -> Vec<ParamSig> {
    params
        .iter()
        .map(|p: &Param| ParamSig {
            name: p.name.clone(),
            ty: p.ty.clone(),
        })
        .collect()
}

/// 语句里有没有 `return`（含嵌套在块 / `if` / `match` 里的）。
///
/// 不进入匿名函数：那里的 `return` 属于它自己。
fn stmt_has_early_return(s: &Stmt) -> bool {
    match s {
        Stmt::Let(l) => expr_has_return(&l.value),
        Stmt::Value { expr, .. } => expr_has_return(expr),
    }
}

fn expr_has_return(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Return(_) => true,
        ExprKind::Block(b) => b.stmts.iter().any(stmt_has_early_return),
        ExprKind::If { cond, then, else_ } => {
            expr_has_return(cond)
                || then.stmts.iter().any(stmt_has_early_return)
                || else_.as_ref().is_some_and(|e| expr_has_return(e))
        }
        ExprKind::Match { scrutinee, arms } => {
            expr_has_return(scrutinee) || arms.iter().any(|a| expr_has_return(&a.body))
        }
        ExprKind::While { cond, body } => {
            expr_has_return(cond) || body.stmts.iter().any(stmt_has_early_return)
        }
        ExprKind::Loop { body } | ExprKind::For { body, .. } => {
            body.stmts.iter().any(stmt_has_early_return)
        }
        ExprKind::Binary { lhs, rhs, .. } => expr_has_return(lhs) || expr_has_return(rhs),
        ExprKind::Unary { rhs, .. } => expr_has_return(rhs),
        ExprKind::Assign { target, value, .. } => expr_has_return(target) || expr_has_return(value),
        ExprKind::Call { callee, args } => {
            expr_has_return(callee) || args.iter().any(expr_has_return)
        }
        ExprKind::MethodCall { recv, args, .. } => {
            expr_has_return(recv) || args.iter().any(expr_has_return)
        }
        ExprKind::Field { obj, .. } | ExprKind::Index { obj, .. } => expr_has_return(obj),
        // 匿名函数的 return 不算外层的
        ExprKind::Closure { .. } => false,
        _ => false,
    }
}

/// `a::Shape` → `Shape`。符号表按短名建，限定名只用于可见性判定。
pub(crate) fn short_name(name: &str) -> &str {
    name.rsplit("::").next().unwrap_or(name)
}

/// 检查一个类型引用里的名字是否存在。
///
/// 只在**标注位置**用：参数、返回、局部变量、字段声明、`as` 目标。
/// 推导出来的 `Ty` 不检查 —— 那是"我们看到了什么"，不是"用户承诺了什么"。
pub(crate) fn check_type_ref(k: &KnownTypes, r: &TypeRef, out: &mut Vec<Diagnostic>) {
    if r.is_dyn {
        if !k.is_trait(&r.name) && !k.has(&r.name) {
            out.push(
                Diagnostic::error(format!("undefined trait `{}`", r.name), r.span)
                    .with_note("`dyn` needs a trait: check the spelling, or add a `trait` declaration"),
            );
        }
        return;
    }
    // trait 当类型用必须写 `dyn`：`Shape` 和 `Sq` 在类型位置同形，
    // 读者分不出"接口约束"和"具体类型"（ADR-027）。
    // 判定要放在 `has` 之前 —— `has` 对 trait 名也返回 true（内建 trait 随时可写）。
    if k.is_trait(&r.name) && !k.is_struct(&r.name) {
        out.push(
            Diagnostic::error(
                format!("trait `{}` used as a type must be written `dyn {}`", r.name, r.name),
                r.span,
            )
            .with_note("`dyn Shape` means anything implementing Shape; write the concrete type `Sq` directly"),
        );
        return;
    }
    // 函数类型的名字也是关键字：查形状里的每个参数和返回类型
    // （认不出的名字在这里就报，别等到调用点才发现写错了）。
    if r.name == "function" {
        if let Some(sig) = &r.fn_sig {
            for p in &sig.params {
                check_type_ref(k, p, out);
            }
            if let Some(t) = &sig.ret {
                check_type_ref(k, t, out);
            }
        }
        return;
    }
    // 容器的名字是关键字，不是符号：只检查实参
    if r.name == "array" || r.name == "dict" || r.name == "column" {
        // `column<P>`（ADR-090）：必须**恰好一个**实参。裸 `column` 没有意义 ——
        // 列的形状（有哪几列）只能由 P 说出来，没有 `column` 这种"什么都能装"。
        if r.name == "column" && r.args.len() != 1 {
            out.push(
                Diagnostic::error(
                    format!(
                        "`column` takes exactly one type parameter, {} given here",
                        r.args.len()
                    ),
                    r.span,
                )
                .with_note("write `column<P>`: P is the row type, and its fields become the columns"),
            );
            return;
        }
        for a in &r.args {
            check_type_ref(k, a, out);
        }
        return;
    }
    // `Option` 已经退役（ADR-025）：`None` 本身就在类型系统里，可能为空写 `T?`。
    // 留一条专属诊断，比"未定义的类型 Option"好读。
    if short_name(&r.name) == "Option" && !k.is_struct(&r.name) {
        out.push(
            Diagnostic::error("there is no `Option` type".to_string(), r.span)
                .with_note("write `T?` (`int?` / `any?`) for something that may be empty; use `Result` to pass errors up"),
        );
        return;
    }
    // Rua 没有泛型（ADR-001）：只有 `array` / `dict` / `Result` 能带实参，其余
    // 名字带了就是写错了。以前这里静默忽略 —— `Result<int, string>` 能过检查，
    // 两个参数一个都没验，`p: P<int>` 也一样。
    if !r.args.is_empty() {
        // `Result<T, E>` 是唯一带参数的非容器类型：`T` 是 `Ok` 的载荷、`E` 是
        // `Err` 的载荷，纯静态信息（运行期就是普通 enum 对象）。
        //
        // **必须写两个**：省略任何一个都会让"这一侧没标注"和"这一侧标成 any"
        // 变成两种写法说同一件事，而静态推导要靠"写了的那个参数"下结论 ——
        // 少一个参数，外面就没法判断这里是"真的不约束"还是"忘了写"。
        // 真不想约束就写 `any`，意图是明的。
        if short_name(&r.name) == "Result" {
            if r.args.len() != 2 {
                out.push(
                    Diagnostic::error(
                        format!(
                            "`Result` takes two type parameters, {} given here",
                            r.args.len()
                        ),
                        r.span,
                    )
                    .with_note(
                        "write `Result<int, string>`: the first is the `Ok` payload, the second the `Err` payload; use `any` on the side you do not constrain",
                    ),
                );
                return;
            }
            for a in &r.args {
                check_type_ref(k, a, out);
            }
            return;
        }
        out.push(
            Diagnostic::error(format!("`{}` does not take type parameters", r.name), r.span)
                .with_note(
                    "Rua has no generics; the only parameterized types are `array<T>` / `dict<K, V>` / `Result<T, E>`",
                ),
        );
        return;
    }
    if !k.has(&r.name) {
        out.push(
            Diagnostic::error(format!("undefined type `{}`", r.name), r.span)
                .with_note("check the spelling; `use` it across modules, and have the host register external types with `declare_struct`"),
        );
    }
}

/// 内建类型名（设计文档 §3.2）。
pub fn is_builtin_type(name: &str) -> bool {
    matches!(
        name,
        "None"
            | "void"
            | "bool"
            | "int"
            | "float"
            | "number"
            | "string"
            | "array"
            | "dict"
            | "object"
            | "function"
    )
}

/// 内建 trait（设计文档 §3.6）。没实现不报错，但实现时按这里的签名查。
///
/// 全部方法都带 `self` —— 内建 trait 描述的是"这个类型自己能做什么"，
/// 没有关联函数形态。
/// 把 `"array<int>"` 这类类型串解析成 `TypeRef`（ADR-034）。
///
/// 认两种形状：值类型（名字 + 可选 `?` + 可选 `<...>`），以及函数类型
/// `function(...) -> T`（ADR-020）。
///
/// 函数类型这一支是给宿主函数用的：`register_type` 的返回类型写成
/// `function(int) -> int`，调用点的实参个数与类型才查得到。以前一律不解析，
/// 那意味着这类宿主函数只能写 `any`，等于放弃检查。
///
/// 解析不出来返回 `None`，调用方按"未标注"处理：那是嵌入方写错了类型串，
/// 报错位置不在脚本里，静默退化比让程序起不来更合适。
fn type_ref_from_str(s: &str) -> Option<rua_syntax::ast::TypeRef> {
    let s = s.trim();
    let (body, nullable) = match s.strip_suffix('?') {
        Some(t) => (t.trim_end(), true),
        None => (s, false),
    };
    // `dyn Trait`：`#[rua::interface]` 生成的签名串里，trait 参数就是这么写的。
    let (body, is_dyn) = match body.strip_prefix("dyn ") {
        Some(t) => (t.trim_start(), true),
        None => (body, false),
    };
    // 函数类型：`function(int) -> int`
    if let Some(open) = body.find('(') {
        let close = body.rfind(')')?;
        if close < open {
            return None;
        }
        let head = body[..open].trim();
        if head != "function" {
            return None;
        }
        let inner = &body[open + 1..close];
        let mut params = Vec::new();
        if !inner.trim().is_empty() {
            for p in split_top_level(inner)? {
                params.push(type_ref_from_str(p)?);
            }
        }
        let tail = body[close + 1..].trim();
        let ret = if tail.is_empty() {
            None
        } else {
            let r = tail.strip_prefix("->")?.trim();
            Some(type_ref_from_str(r)?)
        };
        return Some(rua_syntax::ast::TypeRef {
            name: head.into(),
            nullable,
            is_dyn: false,
            args: Vec::new(),
            fn_sig: Some(Box::new(rua_syntax::ast::FnTypeRef { params, ret })),
            span: Span::empty(),
        });
    }
    let (name, args) = match body.find('<') {
        Some(open) => {
            let inner = body[open + 1..].strip_suffix('>')?;
            let mut out = Vec::new();
            for p in split_top_level(inner)? {
                out.push(type_ref_from_str(p)?);
            }
            (body[..open].trim_end(), out)
        }
        None => (body, Vec::new()),
    };
    if name.is_empty() {
        return None;
    }
    Some(rua_syntax::ast::TypeRef {
        name: name.into(),
        nullable,
        is_dyn,
        args,
        fn_sig: None,
        span: Span::empty(),
    })
}

/// 按顶层逗号切 `"string, array<int>"`，`<>` 里的逗号不算分隔。
fn split_top_level(s: &str) -> Option<Vec<&str>> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (i, c) in s.char_indices() {
        match c {
            '<' => depth += 1,
            '>' => depth = depth.checked_sub(1)?,
            ',' if depth == 0 => {
                out.push(s[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    if depth != 0 {
        return None;
    }
    out.push(s[start..].trim());
    Some(out)
}

pub fn builtin_trait(name: &str) -> Option<TraitInfo> {
    // 表在 `rua-core`：`rua-vm` 的 `has` 也读它，两个 crate 不能互相依赖，
    // 所以只能有个共同的下游（ADR-034）。
    let t = rua_core::descriptor::builtin_trait(name)?;
    let ty = |name: &str| rua_syntax::ast::TypeRef {
        name: name.into(),
        nullable: false,
        is_dyn: false,
        args: Vec::new(),
        fn_sig: None,
        span: Span::empty(),
    };
    Some(TraitInfo {
        // 内建 trait（`Display` / `Add` / ...）没有超 trait
        supers: Vec::new(),
        methods: vec![MethodSig {
            name: t.method.into(),
            arity: t.arity,
            has_self: true,
            // 内建 trait 的签名只有形状，没有具体类型 —— 实现方自己定
            params: vec![None; t.arity],
            // 比较类的返回类型是钉死的（`eq` 归 bool、`cmp` 归 int），写进契约
            // 才能在编译期报错，而不是等 `match` 里拿它当 bool 用。
            ret: t.ret.map(ty),
        }],
        builtin: true,
        span: Span::empty(),
    })
}

// ---------------------------------------------------------------- 便捷查询

impl Symbols {
    /// 顶层函数签名。
    pub fn function(&self, name: &str) -> Option<&FnSig> {
        self.functions.get(name)
    }

    /// 这个名字在本模块里有没有对应的声明（函数 / 类型 / 枚举 / trait / 别名）。
    ///
    /// 只用来区分"`use x;` 里的 `x` 是本模块的项"与"`x` 是个没找到的模块"。
    pub fn has_item(&self, name: &str) -> bool {
        self.functions.contains_key(name)
            || self.consts.contains_key(name)
            || self.structs.contains_key(name)
            || self.enums.contains_key(name)
            || self.traits.contains_key(name)
            || self.aliases.contains_key(name)
    }

    /// 类型是否有这个方法（结构匹配，设计文档 §3.4）。
    pub fn find_method(&self, type_name: &str, method: &str) -> Option<&ImplInfo> {
        self.impls
            .iter()
            .find(|i| i.target == type_name && i.methods.iter().any(|m| m.name == method))
    }

    /// 按名字找 enum 声明。
    ///
    /// `mod a { enum Suit }` 展平后 key 是 `a::Suit`，而源码里可能只写 `Suit`，
    /// 所以先精确匹配、再按末段匹配（与 `KnownTypes::has` 同一套规则）。
    pub fn enum_info(&self, name: &str) -> Option<&EnumInfo> {
        if let Some(e) = self.enums.get(name) {
            return Some(e);
        }
        let s = short_name(name);
        self.enums
            .iter()
            .find(|(k, _)| short_name(k) == s)
            .map(|(_, v)| v)
    }

    /// `Suit::Hearts` → `(Suit 的全名, 变体)`。不是 enum 变体就 `None`。
    pub fn enum_variant(&self, enum_name: &str, variant: &str) -> Option<(&str, &VariantInfo)> {
        let s = short_name(enum_name);
        self.enums
            .iter()
            .find(|(k, _)| short_name(k) == s)
            .and_then(|(k, info)| info.variant(variant).map(|v| (k.as_str(), v)))
    }
}
