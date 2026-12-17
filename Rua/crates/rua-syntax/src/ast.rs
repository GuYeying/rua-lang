//! 语法树。
//!
//! 只有一棵树：解析、类型检查、代码生成共用它 + 侧表（符号表、标注表、trait 表）。
//! 不引入 HIR —— v1 的降糖太少，两棵树只会让"改一处、同步两处"变成常态。
//!
//! 一条硬约束：**每个 `Expr` 自带 span**。诊断要定位到行、JIT 要回映射，
//! 都靠它；等到后面再补等于把所有构造点改一遍。

use rua_core::Span;

use crate::lexer::{Lit, StrLit};

#[derive(Debug, Default)]
pub struct Module {
    pub items: Vec<Item>,
    pub span: Span,
}

#[derive(Debug)]
pub enum Item {
    Use(UseDecl),
    Fn(FnDecl),
    Struct(StructDecl),
    Enum(EnumDecl),
    Trait(TraitDecl),
    Impl(ImplDecl),
    /// `type A = B;` —— 编译期类型别名（ADR-014）。
    TypeAlias(TypeAliasDecl),
    /// `mod a { ... }` / `mod a;` —— 子模块声明（ADR-078）。
    ///
    /// 与文件模块产出同一个东西：模块树上的一个节点。`items` 为空且
    /// `semicolon` 为真时表示"内容在文件里"（`mod a;`）。
    Mod(ModDecl),
    /// `const NAME: T = expr;` —— 编译期常量。
    ///
    /// 只在分析阶段求值并按使用点内联；不产生运行期槽位、根表项或模块初始化代码。
    Const(ConstDecl),
}

/// `pub const NAME: T = expr;`。
///
/// 类型标注是必填的：常量没有运行期赋值点，类型必须由声明处定死，
/// 否则引用方拿到的静态类型会退化成 `any`。
#[derive(Debug)]
pub struct ConstDecl {
    pub is_pub: bool,
    pub name: String,
    pub ty: TypeRef,
    pub value: Expr,
    pub span: Span,
}

/// `mod a { ... }` 或 `mod a;`。
///
/// 不再展平成名字前缀：模块有自己的 `use` 作用域、可见性边界与路径
/// （见 ADR-078）。展平版的实现见 ADR-011，已废弃。
#[derive(Debug)]
pub struct ModDecl {
    pub name: String,
    pub is_pub: bool,
    /// `mod a;` —— 内容来自同目录的 `a.rua`。
    pub semicolon: bool,
    pub items: Vec<Item>,
    pub span: Span,
}

/// 把 `mod a { ... }` 展平成名字前缀（`a::f`），就地替换 [`Item::Mod`]。
///
/// **只给"一个 `Module` 装不下多个模块"的老入口用**（`analyze_with` /
/// `analyze_source` 这类单模块 API）。语言语义以模块图为准（ADR-078）：
/// 图里 `mod` 是真模块，有独立 `use` 作用域与 `pub` 边界。
///
/// 这里的展平只保留名字与前缀，`pub` 折合成 `item_pub && mod_pub` —— 和
/// ADR-011 的行为一致，`mod a;` 已在这一层丧失意义（内容在别的文件里）。
pub fn flatten_mods(module: &mut Module) {
    let items = std::mem::take(&mut module.items);
    module.items = flatten_items(items, "");
}

fn flatten_items(items: Vec<Item>, prefix: &str) -> Vec<Item> {
    // 本层定义的类型名：`impl` 的 target 命中它们时才加前缀
    // （`mod a { struct P {} impl P {} }` → target 变 `a::P`）
    let local: Vec<String> = items
        .iter()
        .filter_map(|it| match it {
            Item::Struct(s) => Some(s.name.clone()),
            Item::Enum(e) => Some(e.name.clone()),
            Item::Trait(t) => Some(t.name.clone()),
            _ => None,
        })
        .collect();
    let is_local = |n: &str| local.iter().any(|x| x == n);

    let mut out = Vec::with_capacity(items.len());
    for it in items {
        match it {
            Item::Mod(m) => {
                let p = if prefix.is_empty() {
                    m.name.clone()
                } else {
                    format!("{prefix}::{}", m.name)
                };
                let mut inner = flatten_items(m.items, &p);
                // 父级私有 → 子级 `pub` 也出不去
                if !m.is_pub {
                    for it in &mut inner {
                        unpub(it);
                    }
                }
                out.append(&mut inner);
            }
            _ if prefix.is_empty() => out.push(it),
            Item::Fn(mut f) => {
                f.name = format!("{prefix}::{}", f.name);
                out.push(Item::Fn(f));
            }
            Item::Struct(mut s) => {
                s.name = format!("{prefix}::{}", s.name);
                out.push(Item::Struct(s));
            }
            Item::Enum(mut e) => {
                e.name = format!("{prefix}::{}", e.name);
                out.push(Item::Enum(e));
            }
            Item::Trait(mut t) => {
                t.name = format!("{prefix}::{}", t.name);
                out.push(Item::Trait(t));
            }
            Item::Impl(mut i) => {
                if is_local(&i.target) {
                    i.target = format!("{prefix}::{}", i.target);
                }
                out.push(Item::Impl(i));
            }
            Item::TypeAlias(mut t) => {
                t.name = format!("{prefix}::{}", t.name);
                out.push(Item::TypeAlias(t));
            }
            Item::Const(mut c) => {
                c.name = format!("{prefix}::{}", c.name);
                out.push(Item::Const(c));
            }
            other => out.push(other),
        }
    }
    out
}

fn unpub(it: &mut Item) {
    match it {
        Item::Fn(f) => f.is_pub = false,
        Item::Struct(s) => s.is_pub = false,
        Item::Enum(e) => e.is_pub = false,
        Item::Trait(t) => t.is_pub = false,
        Item::TypeAlias(t) => t.is_pub = false,
        Item::Const(c) => c.is_pub = false,
        _ => {}
    }
}

impl Item {
    pub fn span(&self) -> Span {
        match self {
            Self::Use(u) => u.span,
            Self::Fn(f) => f.span,
            Self::Struct(s) => s.span,
            Self::Enum(e) => e.span,
            Self::Trait(t) => t.span,
            Self::Impl(i) => i.span,
            Self::TypeAlias(t) => t.span,
            Self::Mod(m) => m.span,
            Self::Const(c) => c.span,
        }
    }
}

// ---------------------------------------------------------------- use

#[derive(Debug)]
pub struct UseDecl {
    /// 完整路径段：`game::entity::Entity` → `["game", "entity", "Entity"]`。
    ///
    /// 最后一段到底是模块还是项，语法层不判断 —— 同一个写法 `use a::b;` 两种都可能，
    /// 交给名字解析（模块表）决定。见 `rua-analysis` 的 `Import`。
    pub path: Vec<String>,
    /// 花括号形态的项列表（`use a::{ X, Y }`）；非花括号形态为 `None`。
    pub items: Option<Vec<UseItem>>,
    /// `use a::Shape as S;`
    pub alias: Option<String>,
    /// `use self::*;` / `use super::*;` / `use crate::*;` —— 把祖先模块的名字显式引入。
    ///
    /// 只允许**向上**看（`self` / `super` / `crate`）：祖先的项本来就在作用域里，
    /// 写它是把"我用了父模块的 X"这件事写出来；横向的 `use a::*` 仍然拒绝，
    /// 那才是"名字从哪来不可追"（ADR-078 补遗）。
    pub glob: bool,
    pub span: Span,
}

#[derive(Debug)]
pub struct UseItem {
    pub name: String,
    pub alias: Option<String>,
    pub span: Span,
}

// ---------------------------------------------------------------- type alias

/// `type Cells = array<array<int>>;` —— 编译期类型别名（ADR-014）。
///
/// 别名**只是给类型起的一个名字**：分析阶段把它展开成 `ty` 指的东西，
/// 之后整条流水线（检查、emit、descriptor）看到的都是目标类型本身。
/// 运行期不产生任何东西 —— 没有新类型、没有新 descriptor、没有新指令。
#[derive(Debug)]
pub struct TypeAliasDecl {
    /// `pub type` —— 跨模块可见。默认私有。
    pub is_pub: bool,
    pub name: String,
    /// 目标类型。可以再引用别的别名（分析阶段递归展开，有环检测）。
    pub ty: TypeRef,
    pub span: Span,
}

// ---------------------------------------------------------------- fn

#[derive(Debug)]
pub struct FnDecl {
    /// `pub fn` —— 跨模块可见。默认私有。
    pub is_pub: bool,
    /// `async fn`（ADR-067）：调用点返回 Future，函数体里可以写 `await`。
    pub is_async: bool,
    pub name: String,
    pub params: Vec<Param>,
    /// `None` 表示未标注。
    pub ret: Option<TypeRef>,
    /// trait 里的方法声明没有函数体。
    pub body: Option<Block>,
    pub span: Span,
}

#[derive(Debug)]
pub struct Param {
    pub name: String,
    pub ty: Option<TypeRef>,
    pub span: Span,
}

/// 类型引用（标注的语法形态）。解析成 `TypeId` 是 resolver 的事。
#[derive(Debug, Clone, PartialEq)]
pub struct TypeRef {
    /// 类型名或路径拼成的短名：`int` `float?` `Player` `array`
    pub name: String,
    /// `T?`
    pub nullable: bool,
    /// `dyn Shape`：trait 当类型用（能力约束，不是具体类型，ADR-027）
    pub is_dyn: bool,
    /// 容器类型实参：`array<int>` 是 `[int]`，`dict<string, int>` 是 `[string, int]`。
    ///
    /// **只用于静态检查，不改变运行期表示**（ADR-013）：`array<int>` 在 VM 里
    /// 还是普通数组，元素还是 16 字节的 `Value`。它的全部价值是让 `a[i]` 的
    /// 静态类型是 `int`，后续运算能走整数快路径。
    pub args: Vec<TypeRef>,
    /// `function(int, string) -> int` 的形状（ADR-020）。
    ///
    /// `None` 表示只写了 `function`：编译器只知道"这是个函数值"，不看形状。
    /// `Some` 表示形状也参与检查 —— 赋进来的函数必须参数个数、参数类型、
    /// 返回类型都对得上。
    pub fn_sig: Option<Box<FnTypeRef>>,
    pub span: Span,
}

/// 函数类型的形状：`(int, string) -> int`。
#[derive(Debug, Clone, PartialEq)]
pub struct FnTypeRef {
    /// 每个参数的类型引用，按位置比对。
    pub params: Vec<TypeRef>,
    /// `-> T`。没写就是 `None`：返回类型不标注、不参与比对。
    pub ret: Option<TypeRef>,
}

// ---------------------------------------------------------------- struct / enum

#[derive(Debug)]
pub struct StructDecl {
    pub is_pub: bool,
    pub name: String,
    pub fields: Vec<FieldDecl>,
    pub span: Span,
}

#[derive(Debug)]
pub struct FieldDecl {
    pub name: String,
    pub ty: TypeRef,
    /// 字段默认值。v1 parser 认，语义层暂不使用。
    pub default: Option<Expr>,
    pub span: Span,
}

#[derive(Debug)]
pub struct EnumDecl {
    pub is_pub: bool,
    pub name: String,
    pub variants: Vec<Variant>,
    pub span: Span,
}

#[derive(Debug)]
pub struct Variant {
    pub name: String,
    pub kind: VariantKind,
    pub span: Span,
}

#[derive(Debug)]
pub enum VariantKind {
    /// `A`
    Unit,
    /// `B(int, string)`
    Tuple(Vec<TypeRef>),
    /// `C { x: int }`
    Struct(Vec<FieldDecl>),
}

// ---------------------------------------------------------------- trait / impl

#[derive(Debug)]
pub struct TraitDecl {
    pub is_pub: bool,
    pub name: String,
    /// 超 trait（`trait A: B + C`）。**只参与静态检查**：`impl A for X` 要求 X
    /// 也实现每个 super；运行期不做任何检查（`has` / `as` / 方法调用只按方法名走）。
    pub supers: Vec<String>,
    pub methods: Vec<TraitMethod>,
    pub span: Span,
}

#[derive(Debug)]
pub struct TraitMethod {
    pub name: String,
    pub params: Vec<Param>,
    pub ret: Option<TypeRef>,
    pub span: Span,
}

#[derive(Debug)]
pub struct ImplDecl {
    /// `impl Shape for Circle` 的 `Shape`；`impl Circle` 时为 `None`。
    pub trait_name: Option<String>,
    pub target: String,
    pub fns: Vec<FnDecl>,
    pub span: Span,
}

// ---------------------------------------------------------------- 语句与块

#[derive(Debug)]
pub enum Stmt {
    Let(LetStmt),
    /// 值语句。`semi` 记录**源码里有没有分号** —— 这不是装饰：
    /// 无分号的末尾值语句是块的值（§2.8），有分号则是丢弃。
    /// AST 不记它，类型检查和代码生成就只能靠猜。
    Value { expr: Expr, semi: bool },
}

impl Stmt {
    pub fn span(&self) -> Span {
        match self {
            Self::Let(l) => l.span,
            Self::Value { expr, .. } => expr.span,
        }
    }
}

#[derive(Debug)]
pub struct LetStmt {
    pub name: String,
    pub ty: Option<TypeRef>,
    pub value: Expr,
    pub span: Span,
}

#[derive(Debug)]
pub struct Block {
    pub stmts: Vec<Stmt>,
    pub span: Span,
}

// ---------------------------------------------------------------- 表达式

#[derive(Debug)]
pub struct Expr {
    pub kind: ExprKind,
    pub span: Span,
}

impl Expr {
    pub fn new(kind: ExprKind, span: Span) -> Self {
        Self { kind, span }
    }
}

#[derive(Debug)]
pub enum ExprKind {
    Lit(Lit),
    Int(i64),
    Float(f64),
    /// 无插值的字符串。
    Str(StrLit),
    /// 带插值的字符串。
    Interp(Vec<StrPiece>),
    Path(Path),
    SelfValue,
    /// `await expr`（ADR-067）。前缀关键字，绑定紧跟的 primary ——
    /// `await f(x) + 1` 是 `(await f(x)) + 1`，与 Python 的 `await_primary` 同一条规则。
    Await(Box<Expr>),
    Unary {
        op: UnOp,
        rhs: Box<Expr>,
    },
    Binary {
        op: BinOp,
        lhs: Box<Expr>,
        rhs: Box<Expr>,
    },
    Assign {
        op: AssignOp,
        target: Box<Expr>,
        value: Box<Expr>,
    },
    /// `a..b` / `a..=b`
    Range {
        start: Option<Box<Expr>>,
        end: Option<Box<Expr>>,
        inclusive: bool,
    },
    Field {
        obj: Box<Expr>,
        name: String,
        name_span: Span,
    },
    Index {
        obj: Box<Expr>,
        index: Box<Expr>,
    },
    Call {
        callee: Box<Expr>,
        args: Vec<Expr>,
    },
    /// `recv.name(args)` —— 与 `Call` 分开，因为分派规则不同（走 descriptor 查方法）。
    MethodCall {
        recv: Box<Expr>,
        name: String,
        args: Vec<Expr>,
        name_span: Span,
    },
    /// `Circle { r: 2.0 }`
    StructLit {
        path: Path,
        fields: Vec<FieldInit>,
    },
    Array(Vec<Expr>),
    Block(Block),
    If {
        cond: Box<Expr>,
        then: Block,
        /// `else` 分支：可能是 `If`（else if）或 `Block`。
        else_: Option<Box<Expr>>,
    },
    Match {
        scrutinee: Box<Expr>,
        arms: Vec<MatchArm>,
    },
    While {
        cond: Box<Expr>,
        body: Block,
    },
    Loop {
        body: Block,
    },
    For {
        bind: String,
        iter: Box<Expr>,
        body: Block,
    },
    Return(Option<Box<Expr>>),
    Break(Option<Box<Expr>>),
    Continue,
    /// 字典字面量 `#{ k: v, ... }`。用 `#{}` 而不是 `{}`：后者已经是块表达式，
    /// 让 parser 去猜"这个 `{` 是块还是字典"要看到第一个 `:` 才知道，回退代价太大。
    Dict(Vec<(Expr, Expr)>),
    /// 匿名函数，**无捕获**（ADR-001 §2）。
    Closure {
        params: Vec<Param>,
        /// `|x: int| -> int { .. }` 的返回类型标注。
        ///
        /// 不写就按函数体推；写了的用处是把"推不出来"的场合钉死 ——
        /// 闭包形参不标注时整条链都会退化成 `any`，标注返回类型能把它截住。
        ret: Option<TypeRef>,
        body: Box<Expr>,
    },
    /// `e?` —— 失败（`Err`）或为空（`None`）时提前返回，否则取出里面的值（ADR-007）。
    Try(Box<Expr>),
    /// `e as T` —— **运行期类型断言**，不是转换（ADR-012）。
    ///
    /// 值必须本来就是 `T`，否则 `Panic`。`1.9 as int` 直接报错，不截断。
    /// 唯一用途是把一个 `any` 重新钉成具体类型，让后续代码（含 AOT）能继续
    /// 按静态类型走。
    Cast {
        expr: Box<Expr>,
        ty: TypeRef,
    },
    /// `x has Trait`：这个值能当 `Trait` 用吗？不是就 `Panic`（ADR-018）。
    ///
    /// 和 `as` 的分工：`as T` 问**身份**，结果静态类型是 `T`；`has T` 问
    /// **能力**，结果静态类型是 `bool` —— trait 不是类型，不进类型系统，
    /// 所以没有 `as Trait` 那种"结果类型无处安放"的歧义。
    Has {
        expr: Box<Expr>,
        /// trait 名，可能带模块前缀（`geo::Shape`）。运行期按末段比。
        trait_name: String,
    },
}

#[derive(Debug)]
pub enum StrPiece {
    Text(String),
    Expr(Expr),
}

#[derive(Debug)]
pub struct FieldInit {
    pub name: String,
    pub value: Expr,
    pub span: Span,
}

#[derive(Debug)]
pub struct MatchArm {
    pub pattern: Pattern,
    /// `pat if cond => body`
    pub guard: Option<Expr>,
    pub body: Expr,
    pub span: Span,
}

#[derive(Debug)]
pub struct Pattern {
    pub kind: PatternKind,
    pub span: Span,
}

#[derive(Debug)]
pub enum PatternKind {
    /// `_`
    Wild,
    Lit(Lit),
    Int(i64),
    Float(f64),
    Str(StrLit),
    /// 大写开头但不是 struct 解构：类型常量或 enum 单元变体。
    ///
    /// `Sq` 是类型模式，`Msg::Quit` 是变体模式 —— parser 没有符号表，
    /// 分不清这两者，交给分析层判定（见 `PatternKind::Variant`）。
    Path(Path),
    /// 小写开头：绑定。
    Binding(String),
    /// `Point { x, y: inner, .. }`：struct 解构（ADR-010）。
    ///
    /// path 是 enum 时（`Msg::Point { x, y }`），语义是**变体解构**：
    /// 先判 `$tag`，再按字段名绑定载荷。两种形态共用这个节点是因为
    /// 语法完全一样，差异只在语义层。
    Struct {
        path: Path,
        fields: Vec<FieldPat>,
        /// 写了 `..`
        rest: bool,
    },
    /// `Msg::Move(a, b)`：enum 元组变体的解构。
    ///
    /// 和 `Struct` 分开是因为括号不同、载荷语义不同：`Struct` 按字段名，
    /// 这个按位置。合并会在分析层和 emit 里反复分支。
    Variant { path: Path, items: Vec<Pattern> },
    /// `1 | 2 | 3`：任一分支匹配即命中。
    Or(Vec<Pattern>),
    /// 类型模式：`int` / `Sq` / `dyn Shape`（ADR-027）。
    ///
    /// 分支内 scrutinee 收窄成该类型。`dyn Shape` 用 `Implements` 判，
    /// 其余用 `IsType` 判。
    Type(TypeRef),
}

/// struct 解构里的一个字段。
#[derive(Debug)]
pub struct FieldPat {
    pub name: String,
    /// `None` 表示简写 `Point { x }`，等价 `x: x`（绑定同名变量）。
    pub pat: Option<Pattern>,
    pub span: Span,
}

// ---------------------------------------------------------------- 运算符

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    /// `&` `|` `^` `<<` `>>` —— 只对 `int` 有意义（ADR-042）。
    BitAnd,
    BitOr,
    BitXor,
    Shl,
    Shr,
    And,
    Or,
}

impl BinOp {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Add => "+",
            Self::Sub => "-",
            Self::Mul => "*",
            Self::Div => "/",
            Self::Rem => "%",
            Self::Eq => "==",
            Self::Ne => "!=",
            Self::Lt => "<",
            Self::Le => "<=",
            Self::Gt => ">",
            Self::Ge => ">=",
            Self::BitAnd => "&",
            Self::BitOr => "|",
            Self::BitXor => "^",
            Self::Shl => "<<",
            Self::Shr => ">>",
            Self::And => "&&",
            Self::Or => "||",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnOp {
    Neg,
    Not,
}

impl UnOp {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Neg => "-",
            Self::Not => "!",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AssignOp {
    Assign,
    AddAssign,
    SubAssign,
    MulAssign,
    DivAssign,
    RemAssign,
    /// 位运算的复合形式（ADR-042）。和算术那五个同构：读 → 算 → 写，
    /// 左值只求值一次；`x &= y` 等价于 `x = x & y`，但 `a[i()] &= 1` 里
    /// `i()` 只跑一遍。
    BitAndAssign,
    BitOrAssign,
    BitXorAssign,
    ShlAssign,
    ShrAssign,
}

impl AssignOp {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Assign => "=",
            Self::AddAssign => "+=",
            Self::SubAssign => "-=",
            Self::MulAssign => "*=",
            Self::DivAssign => "/=",
            Self::RemAssign => "%=",
            Self::BitAndAssign => "&=",
            Self::BitOrAssign => "|=",
            Self::BitXorAssign => "^=",
            Self::ShlAssign => "<<=",
            Self::ShrAssign => ">>=",
        }
    }
}

/// 路径：`a` / `a.b`（模块或类型限定）。
#[derive(Debug)]
pub struct Path {
    pub segments: Vec<String>,
    pub span: Span,
}

impl Path {
    pub fn last(&self) -> &str {
        self.segments.last().map(String::as_str).unwrap_or("")
    }

    pub fn display(&self) -> String {
        self.segments.join(".")
    }
}
