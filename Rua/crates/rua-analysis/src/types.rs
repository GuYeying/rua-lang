//! 表达式级类型推导。
//!
//! 目标只有两个，都来自设计文档 §3.1：
//!
//! 1. **在编译期报出"静态可证"的类型错误**，不猜、不传播假错误。
//! 2. **给 JIT 留一份标注**：每个函数的参数、局部变量推导出的类型，
//!    由后端落成 `SlotType`（§11.2）。这里只给"名字 → 类型"，槽号是后端的事
//!    —— 槽号由寄存器分配决定，和类型无关。
//!
//! 四条规则逐条落地：
//!
//! | 规则 | 实现 |
//! | --- | --- |
//! | 函数签名强类型 | 标注的参数 / 返回 / 局部变量参与检查 |
//! | 返回类型链式传播 | `let x = f()` 里 `x` 拿到 `f` 的标注返回类型 |
//! | 变量不标注即动态 | 未标注变量记录推导结果（给 JIT），但**不做**赋值一致性检查 |
//! | 类型链断裂即放行 | 任一侧是 `Dynamic` → 结果 `Dynamic`，不报错 |
//!
//! 一条纪律：**不因为"推导不出来"报错**。只有两侧都静态可证且确实不相容时才报。
//! 假错误比没有检查更伤 —— 用户会学会忽略诊断。

use std::collections::HashMap;

use rua_syntax::ast::{
    BinOp, Block, ConstDecl, Expr, ExprKind, FnDecl, Item, MatchArm, Module, Path, PatternKind,
    Stmt, TypeRef, UnOp,
};
use rua_syntax::{Diagnostic, Lit, Span};

use crate::{
    ConstInfo, ConstValue, EnumInfo, ExternalSymbols, FnSig, KnownTypes, MethodSig, Symbols,
    TypeAliasInfo, VariantInfo, VariantShape, short_name,
};

// ---------------------------------------------------------------- 类型

/// 名字的末段：`a::Shape` → `Shape`。跨模块比较只认末段。
fn last_seg(name: &str) -> &str {
    name.rsplit("::").next().unwrap_or(name)
}

/// 静态类型。
///
/// `Dynamic` 是唯一的"不知道"，不是错误 —— 它对应设计文档 §3.1 第 3、4 条。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ty {
    None,
    Bool,
    Int,
    Float,
    Number,
    Str,
    Array,
    Dict,
    /// `array<T>`（ADR-013）。**运行期就是 `array`**，这里只记录元素类型。
    ArrayOf(Box<Ty>),
    /// `dict<K, V>`。**运行期就是 `dict`**，键类型仅为静态信息。
    DictOf(Box<Ty>, Box<Ty>),
    /// `column<P>`（ADR-090）：**按列存**的同一个 struct 的多行。
    ///
    /// 与 `ArrayOf` 的区别不是"装了什么"，而是**怎么排**：`array<P>` 一行挨着
    /// 一行，`column<P>` 一列挨着一列。所以整批读一个字段在列上是连续的，
    /// 读一行要跨 N 列各取一格。
    ///
    /// 它有自己的运行期表示（`Value::Column`），不是 `array` 的别名 ——
    /// 这一点和 `ArrayOf` / `DictOf` 那两条"只是静态注解"不同。
    ColumnOf(Box<Ty>),
    /// `Result<T, E>`：`Ok` 与 `Err` 各自的载荷类型。
    ///
    /// 与 `ArrayOf` / `DictOf` 同一条口径：运行期就是普通的 enum 对象
    /// （`Object { $tag, $0 }`），这里只多带两个静态事实 —— 所以
    /// `match r { Ok(v) => v + 1, Err(e) => e }` 不用 `as`，`Ok(3)` 也能当场
    /// 核对。
    ///
    /// 任一侧是 `Dynamic` 就是"不知道那一侧装什么"：`Err(e)` 不知道 `Ok` 侧
    /// 是什么，于是 `Result<动态, string>`；两侧都动态就退化成裸 `Result`。
    ResultOf(Box<Ty>, Box<Ty>),
    /// `Future<T>`（ADR-067）：`async fn f() -> int` 的**调用**结果，
    /// `await` 之后才是 `int`。脚本里不写它 —— 写在签名上的永远是 `await`
    /// 之后的值类型，这一层是调用点推出来的。
    ///
    /// 与 `ArrayOf` 同一条口径：没写参数就是 `Future<any>`（内层 `Dynamic`）。
    Future(Box<Ty>),
    Object,
    /// 函数值。`None` 只知道"这是个函数"（`f: function`）；`Some` 表示形状
    /// 也参与检查（`f: function(int) -> int`，ADR-020）。
    Func(Option<Box<FnTy>>),
    Type,
    /// 用户定义的 struct / enum / 外部类型名。
    Named(String),
    Dynamic,
    /// 永不返回的值：`panic(...)`、`return`、`break` 之后的表达式（ADR-027）。
    ///
    /// 与任何类型兼容，且在与 `T` 合流时**让出**结果（`match` 的
    /// `_ => panic(...)` 分支不会把整体拖成 `any`）。
    Never,
}

/// 函数类型的形状，已经解析成静态类型。
///
/// 未标注的位置是 `Dynamic`（半强类型：标了才管），所以
/// `function(int) -> int` 与 `function(int) -> any` 的比对只比参数。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FnTy {
    pub params: Vec<Ty>,
    pub ret: Box<Ty>,
    /// `async fn`（ADR-067）：调用点给的是 `Future<ret>`，不是 `ret`。
    /// 函数体里 `return` 仍按 `ret` 查 —— 这一位只作用于调用点。
    pub is_async: bool,
}

impl FnTy {
    /// `FnSig`（AST 侧的声明）→ 静态类型。未标注 = `Dynamic`。
    pub fn from_sig(
        sig: &crate::FnSig,
        aliases: &HashMap<String, crate::TypeAliasInfo>,
    ) -> FnTy {
        FnTy {
            is_async: sig.is_async,
            params: sig
                .params
                .iter()
                .map(|p| match &p.ty {
                    Some(t) => TyRef::resolve(t, aliases).ty,
                    None => Ty::Dynamic,
                })
                .collect(),
            ret: Box::new(match &sig.ret {
                Some(t) => TyRef::resolve(t, aliases).ty,
                None => Ty::Dynamic,
            }),
        }
    }
}

impl Ty {
    pub fn from_name(name: &str) -> Ty {
        match name {
            // 空名字 = `f: "任意文字"` 这种纯注解（§3.7.1）：
            // 编译器不知道它是什么，所有检查一律放行
            "" => Ty::Dynamic,
            // `any` 是**源码里显式写的放弃**。它和"编译器推不出来"(`Dynamic`)
            // 在类型检查上完全等价 —— 都是"不知道"，都放行。
            //
            // 不另立 `Ty::Any` 变体：源码是否标注过 `any`，`LocalTy.annotated`
            // 已经记着（`fn f(x: any)` 是 annotated=true，`fn f(x)` 是 false），
            // 再开一个变体只是把同一件事说两遍。AOT 纯度报告要分"用户放弃"和
            // "编译器没推出来"，拿 `annotated` + 源码名判定即可。
            "any" => Ty::Dynamic,
            "None" => Ty::None,
            // `void` 是 `None` 的别名：脚本里写回调签名时可以使用更熟悉的
            // `-> void` / `-> None` / 省略返回类型，三者语义相同。
            "void" => Ty::None,
            "bool" => Ty::Bool,
            "int" => Ty::Int,
            "float" => Ty::Float,
            "number" => Ty::Number,
            "string" => Ty::Str,
            "array" => Ty::Array,
            "dict" => Ty::Dict,
            "object" => Ty::Object,
            "function" => Ty::Func(None),
            _ => Ty::Named(name.to_string()),
        }
    }

    /// `function(...)` 的形状显示（诊断用）。
    fn fn_shape(head: &str, s: &FnTy) -> String {
        let ps: Vec<String> = s.params.iter().map(|t| t.display()).collect();
        // 返回类型没标注就不写 `->`，免得诊断里出现 "-> 动态"
        if *s.ret == Ty::Dynamic {
            format!("{head}({})", ps.join(", "))
        } else {
            format!("{head}({}) -> {}", ps.join(", "), s.ret.display())
        }
    }

    /// 是否"不确定"。`Dynamic` 是推导不出来；`Named` 是用户类型名 ——
    /// 两者都不做赋值一致性检查（§3.1 第 3、4 条）。
    ///
    /// 容器类型本身**不算**动态：`array<int>` 是一个确定的类型，
    /// 元素类型单独由 `compatible` 比较。
    pub fn is_dynamic(&self) -> bool {
        matches!(self, Ty::Dynamic | Ty::Named(_))
    }

    /// 是否数值（`int` / `float` / `number`）—— 算术快路径的判定。
    pub fn is_numeric(&self) -> bool {
        matches!(self, Ty::Int | Ty::Float | Ty::Number)
    }

    /// 诊断里显示的名字。
    pub fn display(&self) -> String {
        match self {
            Ty::None => "None".into(),
            Ty::Bool => "bool".into(),
            Ty::Int => "int".into(),
            Ty::Float => "float".into(),
            Ty::Number => "number".into(),
            Ty::Str => "string".into(),
            Ty::Array => "array".into(),
            Ty::Dict => "dict".into(),
            Ty::ArrayOf(t) => format!("array<{}>", t.display()),
            Ty::ColumnOf(t) => format!("column<{}>", t.display()),
            Ty::ResultOf(t, e) if t.is_dynamic() && e.is_dynamic() => "Result".into(),
            // 两侧都打出来，而且把"不约束"打成 `any` —— 用户**必须**写两个参数，
            // 诊断里的写法要能原样抄回去（`动态` 不是能写的东西）。
            Ty::ResultOf(t, e) => {
                let side = |x: &Ty| {
                    if x.is_dynamic() {
                        "any".to_string()
                    } else {
                        x.display()
                    }
                };
                format!("Result<{}, {}>", side(t), side(e))
            }
            Ty::Future(t) => format!("Future<{}>", t.display()),
            Ty::DictOf(k, v) => format!("dict<{}, {}>", k.display(), v.display()),
            Ty::Object => "object".into(),
            Ty::Func(None) => "function".into(),
            Ty::Func(Some(s)) => Self::fn_shape("function", s),
            Ty::Type => "type".into(),
            Ty::Named(n) => last_seg(n).to_string(),
            Ty::Dynamic => "dynamic".into(),
            Ty::Never => "never".into(),
        }
    }

    /// 值的 `type_id`（JIT 标注与 `as` 断言用）。
    ///
    /// 内建类型住在 `0x100` 段，用户类型住在 `0..` 段（它们的 id 就是
    /// `Unit.types` 的下标，反射靠这个下标直接取 descriptor）。
    /// 两段必须分开：否则 `x as int`（id=0x102）会把 id 恰好是 0x102 的
    /// struct 认成整数。
    pub fn type_id(&self) -> u32 {
        const BUILTIN: u32 = 0x100;
        match self {
            Ty::None => BUILTIN + 1,
            Ty::Bool => BUILTIN + 2,
            Ty::Int => BUILTIN + 3,
            Ty::Float => BUILTIN + 4,
            Ty::Number => BUILTIN + 5,
            Ty::Str => BUILTIN + 6,
            Ty::Array => BUILTIN + 7,
            Ty::Dict => BUILTIN + 8,
            // `array<int>` 在运行期就是数组：断言只看"是不是数组"，元素类型
            // 编译期已经查过。`as` 到容器类型因此等价于 `as array`。
            Ty::ArrayOf(_) => BUILTIN + 7,
            Ty::DictOf(_, _) => BUILTIN + 8,
            Ty::Object => BUILTIN + 9,
            Ty::Func(_) => BUILTIN + 10,
            Ty::Type => BUILTIN + 11,
            // `Future<T>` 运行期就是一个句柄，与 `array<int>` 同理：断言只看
            // "是不是句柄"。它**必须**有自己的号 —— 落进下面的 `_ => 0` 就是
            // 与 `None` 撞号，JIT 按判别值分类槽位时会把句柄当成空值。
            //
            // 以前这里写的是 `BUILTIN + 11`，正好撞上 `type`（`0x10b`），
            // 于是 `Op::CheckType` 拿 Future 的号去比 `0x101 + Kind::Future`
            // （= `0x10c`）永远不相等。ADR-071 顺手改对：内建编号的公式只有一条，
            // `0x101 + Kind`。
            Ty::Future(_) => BUILTIN + 12,
            // 列组（ADR-090）：`0x101 + Kind::Column`，`Kind::Column` 是 15。
            Ty::ColumnOf(_) => BUILTIN + 16,
            // `never` 没有运行期值，不存在"它是什么类型"的问题。
            Ty::Never => 0,
            _ => 0,
        }
    }

    /// 两个类型是否可能相容。`Dynamic` 与 `Named` 一律视为相容（放行）。
    ///
    /// 为什么 `Named` 也放行：trait 对象标注（`f: Fn1`）要能收任何实现了
    /// `Fn1` 的类型，而"谁实现了谁"要查符号表，`Ty` 这一层没有上下文。
    /// 收紧成"两个 struct 名不同即不兼容"会误伤 trait 分派，
    /// 这类检查必须放在有 `Symbols` 的地方，见 ADR-012。
    pub fn compatible(&self, other: &Ty) -> bool {
        // `never` 永不返回（`panic`、`return` 之后），可以出现在任何位置。
        if *self == Ty::Never || *other == Ty::Never {
            return true;
        }
        // 只有 `any` 是真的"什么都不知道"。`Named` 以前也算在这里，导致
        // `P` 和 `int` 被判成兼容 —— 具名类型与内建类型之间的检查全是空的。
        if *self == Ty::Dynamic || *other == Ty::Dynamic {
            return true;
        }
        if self == other {
            return true;
        }
        // `Result<T, E>` 与裸 `Result` / `Named("Result")` 是同一个运行期类型，
        // 只是静态上多（少）两个载荷事实 —— 两个方向都放行，否则
        // `fn f() -> Result` 的返回值就装不进 `Result<int, string>` 变量。
        match (self, other) {
            (Ty::ResultOf(a, b), Ty::ResultOf(c, d)) => {
                return a.compatible(c) && b.compatible(d);
            }
            (Ty::ResultOf(..), Ty::Named(n)) | (Ty::Named(n), Ty::ResultOf(..))
                if short_name(n) == "Result" =>
            {
                return true
            }
            _ => {}
        }
        // 具名类型的身份（`Vec2` 和 `geo::Vec2` 是不是一个）要模块上下文，
        // 这里只管"两边都是具名就交给 `check_value` 用 `same_named` 判"；
        // 一边具名一边内建，没有兼容关系。
        if matches!(self, Ty::Named(_)) || matches!(other, Ty::Named(_)) {
            // `Result` 是 ADR-007 的内建约定名，底层就是 dict。
            // `Option` 已退役（ADR-025），不再有特例。
            let named_as = |t: &Ty, want: &str| match t {
                Ty::Named(n) => short_name(n) == want,
                _ => false,
            };
            let dict_like = |t: &Ty| matches!(t, Ty::Dict | Ty::DictOf(..) | Ty::None);
            if named_as(self, "Result") {
                return dict_like(other) || matches!(other, Ty::Named(_));
            }
            if named_as(other, "Result") {
                return dict_like(self) || matches!(self, Ty::Named(_));
            }
            return matches!((self, other), (Ty::Named(_), Ty::Named(_)));
        }
        // int / float 在算术与比较里互相提升，`number` 是兜底盒
        if self.is_numeric() && other.is_numeric() {
            return true;
        }
        // 容器：`array<int>` 是 `array` 的子类型；两个带实参的按元素协变比较。
        // `array<int>` 传 `array<float>` 不兼容 —— 这正是加注解想要的检查。
        match (self, other) {
            (Ty::Array, Ty::ArrayOf(_)) | (Ty::ArrayOf(_), Ty::Array) => true,
            (Ty::Dict, Ty::DictOf(..)) | (Ty::DictOf(..), Ty::Dict) => true,
            (Ty::ArrayOf(a), Ty::ArrayOf(b)) => a.compatible(b),
            // `Future<T>`：跨线程回来的句柄静态上永远是 `Future<any>`（`Wire` 把内层
            // 抹掉了），要求它精确匹配内层就等于让 `thread::spawn` 那条路无法赋值。
            // 内层按协变比即可 —— `Future<any>` 对任何内层都走上面 `Dynamic` 的早退。
            (Ty::Future(a), Ty::Future(b)) => a.compatible(b),
            (Ty::DictOf(k1, v1), Ty::DictOf(k2, v2)) => {
                k1.compatible(k2) && v1.compatible(v2)
            }
            // 函数：两边都有形状就按位置比 —— 参数少一个、类型不对都算不兼容；
            // 一边没形状（`f: function`）就放行，它只要求"是函数"。
            (Ty::Func(Some(a)), Ty::Func(Some(b))) => {
                a.params.len() == b.params.len()
                    && a.params.iter().zip(&b.params).all(|(x, y)| x.compatible(y))
                    && a.ret.compatible(&b.ret)
            }
            (Ty::Func(_), Ty::Func(None)) | (Ty::Func(None), Ty::Func(_)) => true,
            _ => false,
        }
    }
}

/// 带可空位的类型：`Player?` 的 `nullable` 为真。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TyRef {
    pub ty: Ty,
    pub nullable: bool,
}

impl TyRef {
    pub const fn new(ty: Ty) -> Self {
        Self {
            ty,
            nullable: false,
        }
    }

    /// "未标注"的类型：`any` 但可空（ADR-030）。
    ///
    /// 它和显式 `any` 的区别只有空性 —— 未标注的意思是"我什么都没说"，
    /// 所以不该因为传了 `None` 就报错；写了 `any` 才是"任意非空值"的承诺。
    pub const fn unannotated() -> Self {
        Self {
            ty: Ty::Dynamic,
            nullable: true,
        }
    }

    /// 这个类型是否可能是 `None`（`None` 本身，或标了可空）。
    pub fn may_be_none(&self) -> bool {
        self.ty == Ty::None || self.nullable
    }

    pub fn from_opt(r: &Option<TypeRef>) -> Self {
        match r {
            Some(t) => Self::from_ref(t),
            None => Self::new(Ty::Dynamic),
        }
    }

    pub fn from_ref(r: &TypeRef) -> Self {
        let ty = if let Some(sig) = &r.fn_sig {
            // `function(int) -> int` 的形状是真契约（ADR-020）。
            let ft = Box::new(FnTy {
                is_async: false,
                params: sig.params.iter().map(|p| TyRef::from_ref(p).ty).collect(),
                ret: Box::new(match &sig.ret {
                    Some(t) => TyRef::from_ref(t).ty,
                    None => Ty::Dynamic,
                }),
            });
            Ty::Func(Some(ft))
        } else if r.is_dyn {
            // `dyn Shape`：以前这里抹成 `Object`，把 trait 身份丢了。
            // 保留名字后，`array<dyn Shape>` 才有意义，静态检查也能回答
            // "这个参数要一个实现了 Shape 的对象"。`Named` 本身放行，
            // 所以不会因为"看起来像 struct 名"就误报。
            Ty::Named(r.name.clone())
        } else if r.name == "array" && r.args.len() == 1 {
            Ty::ArrayOf(Box::new(TyRef::from_ref(&r.args[0]).ty))
        } else if r.name == "column" && r.args.len() == 1 {
            // `column<P>`（ADR-090）：和 `array<P>` 同一种写法，不同的容器。
            Ty::ColumnOf(Box::new(TyRef::from_ref(&r.args[0]).ty))
        } else if r.name == "dict" && r.args.len() == 2 {
            Ty::DictOf(
                Box::new(TyRef::from_ref(&r.args[0]).ty),
                Box::new(TyRef::from_ref(&r.args[1]).ty),
            )
        } else {
            Ty::from_name(&r.name)
        };
        Self {
            ty,
            nullable: r.nullable,
        }
    }

    pub fn is_dynamic(&self) -> bool {
        self.ty.is_dynamic()
    }

    /// 展开类型别名后转成 `TyRef`（ADR-014）。
    ///
    /// `aliases` 为空时与 [`TyRef::from_ref`] 完全等价。展开是**纯编译期**动作：
    /// 别名不产生任何运行期表示，所以展开多少次都不影响生成的代码。
    ///
    /// 环已经在 `check_alias_cycles` 拦下；这里的深度上限只是防御
    /// （也挡住 `type A = array<A>;` 这种间接自引用，它不算"环"但同样无解）。
    pub fn resolve(r: &TypeRef, aliases: &HashMap<String, TypeAliasInfo>) -> TyRef {
        Self::resolve_depth(r, aliases, 0)
    }

    fn resolve_depth(r: &TypeRef, aliases: &HashMap<String, TypeAliasInfo>, depth: u8) -> TyRef {
        if depth > 32 {
            return Self::new(Ty::Dynamic);
        }
        // `dyn X` 不是别名位置：它要的是"实现了 X"这个约束，不是 X 本身。
        if !r.is_dyn {
            // 使用点会先 `qualify`（`Id` → `main::Id`），而别名表按**裸名**登记
            // （收集期还没有限定名）。所以先按原名查，查不到再剥一层模块前缀按
            // 末段查 —— 少了这一步，`type Id = int; fn f(x: Id)` 在多模块路径下
            // 会报"期望 int，实际 Id"，而单文件路径（module 为空串）却正常。
            // 末段回退与 `same_named` 的比对约定同源：跨模块同名别名 v1 接受，
            // 真正可靠的比较要等 `TypeId`。
            let short = r.name.rsplit_once("::").map(|(_, s)| s);
            if let Some(info) = aliases
                .get(&r.name)
                .or_else(|| short.and_then(|s| aliases.get(s)))
            {
                let mut t = Self::resolve_depth(&info.ty, aliases, depth + 1);
                // `type X = int;` 之后写 `X?` 仍是可空 —— 可空位挂在**使用处**，
                // 不随别名走，否则 `type X = int?;` 会让所有 X 都变可空。
                t.nullable |= r.nullable;
                return t;
            }
        }
        let ty = if let Some(sig) = &r.fn_sig {
            // 与 `from_ref` 同一条：形状一样，只有变体不同（ADR-020 / 069）。
            let ft = Box::new(FnTy {
                is_async: false,
                params: sig
                    .params
                    .iter()
                    .map(|p| Self::resolve_depth(p, aliases, depth + 1).ty)
                    .collect(),
                ret: Box::new(match &sig.ret {
                    Some(t) => Self::resolve_depth(t, aliases, depth + 1).ty,
                    None => Ty::Dynamic,
                }),
            });
            Ty::Func(Some(ft))
        } else if r.is_dyn {
            Ty::Named(r.name.clone())
        } else if r.name == "array" && r.args.len() == 1 {
            Ty::ArrayOf(Box::new(
                Self::resolve_depth(&r.args[0], aliases, depth + 1).ty,
            ))
        } else if r.name == "column" && r.args.len() == 1 {
            Ty::ColumnOf(Box::new(
                Self::resolve_depth(&r.args[0], aliases, depth + 1).ty,
            ))
        } else if short_name(&r.name) == "Result" && (1..=2).contains(&r.args.len()) {
            // `Result<int, string>`：`Ok` / `Err` 各自的载荷类型，运行期还是
            // 那个 enum。参数**个数**由 `check_type_ref` 把关（必须两个）；这里
            // 对少写一个宽容处理，只是为了不让一个错引出满屏连带的 `any` 报错。
            let ok = Self::resolve_depth(&r.args[0], aliases, depth + 1).ty;
            let err = match r.args.get(1) {
                Some(a) => Self::resolve_depth(a, aliases, depth + 1).ty,
                None => Ty::Dynamic,
            };
            Ty::ResultOf(Box::new(ok), Box::new(err))
        } else if r.name == "dict" && r.args.len() == 2 {
            Ty::DictOf(
                Box::new(Self::resolve_depth(&r.args[0], aliases, depth + 1).ty),
                Box::new(Self::resolve_depth(&r.args[1], aliases, depth + 1).ty),
            )
        } else {
            Ty::from_name(&r.name)
        };
        Self {
            ty,
            nullable: r.nullable,
        }
    }
}

// ---------------------------------------------------------------- 标注表

/// 一个局部变量（或参数）的推导结果。
#[derive(Clone, Debug)]
pub struct LocalTy {
    pub name: String,
    pub ty: TyRef,
    /// 源码里写了标注。未标注的变量不进强检查，但仍记录推导类型给 JIT。
    pub annotated: bool,
    pub span: Span,
}

/// 一个函数的类型信息。
#[derive(Clone, Debug)]
pub struct FnTypes {
    /// 顶层函数名；impl 方法是 `Type::method`。
    pub name: String,
    pub params: Vec<LocalTy>,
    pub locals: Vec<LocalTy>,
    pub ret: TyRef,
    /// 函数体尾表达式的类型（`None` 表示不产出值）。
    pub tail: Ty,
}

/// 整模块的标注表。
#[derive(Debug, Default)]
pub struct TypeTable {
    fns: HashMap<String, FnTypes>,
    /// 常量引用表达式的 span → 编译期内联值。
    ///
    /// 编译器只消费分析阶段已经解析好的结果，不重复做一遍名字解析 ——
    /// 否则 `use` 别名、模块前缀等规则会在分析层和编译层各实现一次。
    const_values: HashMap<(u32, u32), ConstValue>,
}

impl TypeTable {
    pub fn function(&self, name: &str) -> Option<&FnTypes> {
        self.fns.get(name)
    }

    /// 某个表达式位置上的 `const` 引用最终内联成什么值。
    pub fn const_value(&self, span: Span) -> Option<&ConstValue> {
        self.const_values.get(&(span.start, span.end))
    }

    fn record_const(&mut self, span: Span, value: ConstValue) {
        self.const_values.insert((span.start, span.end), value);
    }

    pub fn functions(&self) -> impl Iterator<Item = &FnTypes> {
        self.fns.values()
    }

    pub fn len(&self) -> usize {
        self.fns.len()
    }

    pub fn is_empty(&self) -> bool {
        self.fns.is_empty()
    }

    fn insert(&mut self, f: FnTypes) {
        self.fns.insert(f.name.clone(), f);
    }
}

// ---------------------------------------------------------------- 入口

/// 对整个模块做类型推导。
///
/// 需要符号表（struct 字段、函数签名）已经建好，所以必须在 `collect` 之后跑。
/// `impls` 是**全程序**的 `(trait, 目标类型)` 表：`impl A for T` 写在别的模块里
/// 也算数，只看本模块会假报（§3.6.1）。
pub fn infer_module<'a>(
    logical: &str,
    module: &'a Module,
    symbols: &'a Symbols,
    impls: &'a [(Option<String>, String)],
    impls_complete: bool,
    known: &'a KnownTypes,
    external: &'a ExternalSymbols,
) -> (TypeTable, Vec<Diagnostic>, HashMap<String, ConstInfo>) {
    let mut const_decls: HashMap<String, &'a ConstDecl> = HashMap::new();
    for item in &module.items {
        if let Item::Const(c) = item {
            const_decls.insert(c.name.clone(), c);
        }
    }
    let mut inf = Infer {
        module: logical.to_string(),
        current: String::new(),
        in_async: false,
        symbols,
        aliases: &symbols.aliases,
        known,
        impls,
        impls_complete,
        external,
        table: TypeTable::default(),
        diags: Vec::new(),
        const_decls,
        local_consts: HashMap::new(),
        const_stack: Vec::new(),
    };
    // 先按声明顺序求值本模块的常量；常量之间可以互相引用（递归求值 + 环检测）。
    let const_names: Vec<String> = inf.const_decls.keys().cloned().collect();
    for name in const_names {
        inf.ensure_const(&name, inf.const_decls[&name].span);
    }
    for item in &module.items {
        match item {
            Item::Fn(f) => inf.function(f, f.name.clone(), None),
            Item::Impl(i) => {
                let target = i.target.clone();
                for f in &i.fns {
                    let name = format!("{}::{}", target, f.name);
                    inf.function(f, name, Some(&target));
                }
            }
            _ => {}
        }
    }
    let consts = std::mem::take(&mut inf.local_consts);
    (inf.table, inf.diags, consts)
}

/// 模块路径规则统一放在 `rua_core::path`：`rua-syntax` 要在解析后归一化
/// `crate::` / `self::` / `super::`，`rua-analysis` 要在 `use` 解析时用，
/// 两边必须是同一份实现（ADR-078）。
pub use rua_core::path::{join_module, split_module_prefix};
/// 把一个裸类型名解析成限定名（`mod a` 里的 `Point` → `a::Point`）。
///
/// 回退顺序：由内层到外层的 `mod` 前缀 → `use` 绑定 → 原名。空名字、内建
/// 类型、已带 `::` 的名字都原样返回。抽成自由函数是给模块图用的：跨模块
/// `impl` 去重没有 `Infer` 上下文，但规则必须和这里一模一样。
pub fn qualify_name(
    name: &str,
    module: &str,
    current: &str,
    symbols: &Symbols,
    known: &KnownTypes,
) -> String {
    // 空名字（`f: "..."`）、内建类型、已带路径的名字原样返回
    if name.is_empty() || name.contains("::") || crate::is_builtin_type(name) || name == "any" {
        return name.to_string();
    }
    // 作用域由外向内：模块顶层在前，`mod` 前缀在后（越后越内层）。
    // 查找时反向遍历，所以 `mod a` 里写 `Point` 先试 `a::Point`，再试外层。
    let mut scopes: Vec<String> = vec![module.to_string()];
    if let Some((prefix, _)) = current.rsplit_once("::") {
        let segs: Vec<&str> = prefix.split("::").collect();
        for i in 1..=segs.len() {
            scopes.push(segs[..i].join("::"));
        }
    }
    // 由内向外试
    for s in scopes.iter().rev() {
        let cand = if s.is_empty() {
            name.to_string()
        } else {
            format!("{s}::{name}")
        };
        if is_type_defined_in(&cand, module, symbols, known) {
            return cand;
        }
    }
    // `use` 绑定：`use geo::Vec2;` 之后写 `Vec2` 指 `geo::Vec2`
    for imp in &symbols.imports {
        for (local, orig) in &imp.names {
            if local == name {
                let m = imp.module.join("::");
                return if m.is_empty() {
                    orig.clone()
                } else {
                    format!("{m}::{orig}")
                };
            }
        }
    }
    name.to_string()
}

/// 限定名是不是本模块（或已知外部）定义的类型。
pub fn is_type_defined_in(
    full: &str,
    module: &str,
    symbols: &Symbols,
    known: &KnownTypes,
) -> bool {
    let local = match full.strip_prefix(&format!("{module}::")) {
        Some(s) if !module.is_empty() => s,
        _ => full,
    };
    symbols.structs.contains_key(local)
        || symbols.enums.contains_key(local)
        || symbols.traits.contains_key(local)
        || symbols.aliases.contains_key(local)
        || known.structs.contains(full)
        || known.enums.contains(full)
        || known.traits.contains(full)
        // 句柄也算"这个模块里有的类型"：`File` 不能被限定成 `main::File`，
        // 否则 `type_methods` 的键（裸名）就对不上了。
        || known.handles.contains(short_name(full))
}

enum ConstTarget {
    Local(String),
    Value(ConstInfo),
}

fn const_num(v: &ConstValue) -> f64 {
    match v {
        ConstValue::Int(i) => *i as f64,
        ConstValue::Float(f) => *f,
        _ => 0.0,
    }
}

struct Infer<'a> {
    /// 本模块的逻辑名（`""` 表示单文件/脚本）。限定名 = `模块::名字`。
    module: String,
    /// 当前正在推导的函数，形如 `geo::a::mk` —— `mod` 内的名字要靠它找前缀作用域。
    current: String,
    /// 当前函数是不是 `async fn`（ADR-067）：`await` **只**在这里合法。
    /// 与 `current` 一样，检查每个函数时直接覆盖，不做保存/恢复 ——
    /// 函数是顺序处理的，不会嵌套。
    in_async: bool,
    symbols: &'a Symbols,
    /// 类型别名表（ADR-014）。展开在每个使用点发生，不在收集期。
    aliases: &'a HashMap<String, TypeAliasInfo>,
    /// "这个名字是不是一个真类型"的答案表。没有它，拼错的名字只能落到
    /// `Named` 然后被当成动态放行 —— 那正是 `Piont` 一直没被拦下的原因。
    known: &'a KnownTypes,
    /// 外部声明表：跨模块函数签名、struct 字段、方法签名都在这里。
    /// `p.x` / `p.tag()` / `geo::mk(1)` 的类型全靠它。
    external: &'a ExternalSymbols,
    /// 全程序 impl 表，用来回答"这个具名类型实现了 trait 吗"
    impls: &'a [(Option<String>, String)],
    /// impl 表是否可信：有依赖没加载成功时为 `false`，此时不做 trait 断言
    impls_complete: bool,
    table: TypeTable,
    diags: Vec<Diagnostic>,
    const_decls: HashMap<String, &'a ConstDecl>,
    /// 本模块已求值的常量（包括求值失败的占位，值为 `None`）。
    local_consts: HashMap<String, ConstInfo>,
    /// 正在求值的常量栈：用来报循环依赖而不是无限递归。
    const_stack: Vec<String>,
}

impl<'a> Infer<'a> {
    fn error(&mut self, msg: impl Into<String>, span: Span) {
        self.diags.push(Diagnostic::error(msg, span));
    }

    /// 常量路径的全部候选全名：精确名、模块别名展开、`use` 项绑定、
    /// 逐层 `mod` 前缀、本模块根。
    fn const_candidates(&self, name: &str) -> Vec<String> {
        let mut out = vec![name.to_string()];
        if let Some((head, rest)) = name.split_once("::") {
            for imp in &self.symbols.imports {
                if imp.binds_module && imp.module.last().is_some_and(|s| s == head) {
                    out.push(format!("{}::{rest}", imp.module.join("::")));
                }
            }
        } else {
            for imp in &self.symbols.imports {
                if imp.binds_module || imp.glob {
                    continue;
                }
                for (local, orig) in &imp.names {
                    if local == name {
                        let m = imp.module.join("::");
                        out.push(if m.is_empty() {
                            orig.clone()
                        } else {
                            format!("{m}::{orig}")
                        });
                    }
                }
            }
        }
        let mut cur = self.current.clone();
        while let Some(pos) = cur.rfind("::") {
            cur.truncate(pos);
            out.push(format!("{cur}::{name}"));
        }
        if !self.module.is_empty() {
            out.push(format!("{}::{name}", self.module));
        }
        out
    }

    fn const_target(&self, p: &Path) -> Option<ConstTarget> {
        let name = p.segments.join("::");
        for cand in self.const_candidates(&name) {
            if let Some(info) = self.local_consts.get(&cand) {
                return Some(ConstTarget::Value(info.clone()));
            }
            if self.const_decls.contains_key(&cand) {
                return Some(ConstTarget::Local(cand));
            }
            if let Some(info) = self.external.consts.get(&cand) {
                return Some(ConstTarget::Value(info.clone()));
            }
        }
        None
    }

    /// 函数体内引用常量：返回已经求值的常量信息。
    fn const_for_path(&self, p: &Path) -> Option<ConstInfo> {
        match self.const_target(p)? {
            ConstTarget::Value(info) => Some(info),
            ConstTarget::Local(name) => self.local_consts.get(&name).cloned(),
        }
    }

    /// 递归求值一个本模块常量并写入 `local_consts`。
    ///
    /// 结果（包括失败占位）只写一次：依赖它的后续常量不会重复报同一处错误。
    fn ensure_const(&mut self, name: &str, use_span: Span) -> Option<ConstInfo> {
        if let Some(info) = self.local_consts.get(name) {
            return Some(info.clone());
        }
        if self.const_stack.iter().any(|n| n == name) {
            let mut chain = self.const_stack.clone();
            chain.push(name.to_string());
            self.error(
                format!("cyclic constant dependency: {}", chain.join(" -> ")),
                use_span,
            );
            return None;
        }
        let Some(decl) = self.const_decls.get(name).copied() else {
            return None;
        };
        self.const_stack.push(name.to_string());
        let saved_current = std::mem::replace(&mut self.current, name.to_string());
        let declared = self.resolve_ref(&decl.ty);
        let value = self
            .eval_const_expr(&decl.value)
            .and_then(|v| self.check_const_type(name, &declared, v, decl.span));
        self.current = saved_current;
        self.const_stack.pop();
        let info = ConstInfo {
            ty: declared,
            value,
            span: decl.span,
        };
        self.local_consts.insert(name.to_string(), info.clone());
        Some(info)
    }

    /// 把求值结果校验到声明的类型。
    ///
    /// 唯一允许的隐式转换是 `int → float`（常量字面量 `1` 作 `float` 用）；
    /// 其他不匹配都在检查阶段报错，不把错误拖到运行期。
    fn check_const_type(
        &mut self,
        name: &str,
        declared: &TyRef,
        value: ConstValue,
        span: Span,
    ) -> Option<ConstValue> {
        let actual = value.ty();
        let value = if declared.ty == Ty::Float && actual == Ty::Int {
            match value {
                ConstValue::Int(i) => ConstValue::Float(i as f64),
                other => other,
            }
        } else {
            value
        };
        let actual = value.ty();
        if declared.ty == Ty::Int && actual == Ty::Float {
            self.error(
                format!(
                    "constant `{name}` is declared as `{}`, but its initializer is `{}`",
                    declared.ty.display(),
                    actual.display()
                ),
                span,
            );
            return None;
        }
        let compatible = declared.ty.compatible(&actual)
            || (actual == Ty::None && (declared.nullable || declared.ty == Ty::Dynamic));
        if !compatible {
            let shown = if declared.nullable {
                format!("{}?", declared.ty.display())
            } else {
                declared.ty.display()
            };
            self.error(
                format!(
                    "constant `{name}` is declared as `{shown}`, but its initializer is `{}`",
                    actual.display()
                ),
                span,
            );
            return None;
        }
        Some(value)
    }

    fn eval_const_path(&mut self, p: &Path) -> Option<ConstValue> {
        let name = p.segments.join("::");
        match self.const_target(p) {
            Some(ConstTarget::Value(info)) => info.value,
            Some(ConstTarget::Local(local)) => self.ensure_const(&local, p.span)?.value,
            None => {
                self.error(
                    format!(
                        "`{name}` is not a constant; a constant initializer can only use literals, other constants, and pure operators"
                    ),
                    p.span,
                );
                None
            }
        }
    }

    fn const_op_mismatch(
        &mut self,
        op: BinOp,
        l: &ConstValue,
        r: &ConstValue,
        span: Span,
    ) -> Option<ConstValue> {
        self.error(
            format!(
                "operator `{}` cannot be applied to `{}` and `{}` in a constant expression",
                op.as_str(),
                l.ty().display(),
                r.ty().display()
            ),
            span,
        );
        None
    }

    fn const_not_allowed(&mut self, what: &str, span: Span) -> Option<ConstValue> {
        self.error(
            format!(
                "{what} is not allowed in a constant expression; constants support literals, other constants, and pure operators"
            ),
            span,
        );
        None
    }

    fn eval_const_expr(&mut self, e: &Expr) -> Option<ConstValue> {
        match &e.kind {
            ExprKind::Lit(Lit::Bool(b)) => Some(ConstValue::Bool(*b)),
            ExprKind::Lit(Lit::None) => Some(ConstValue::None),
            ExprKind::Int(v) => Some(ConstValue::Int(*v)),
            ExprKind::Float(v) => Some(ConstValue::Float(*v)),
            ExprKind::Str(s) => match s.as_text() {
                Some(t) => Some(ConstValue::Str(t.to_string())),
                None => self.const_not_allowed("a string interpolation", e.span),
            },
            ExprKind::Path(p) => self.eval_const_path(p),
            ExprKind::Unary { op, rhs } => {
                let v = self.eval_const_expr(rhs)?;
                match (op, v) {
                    (UnOp::Neg, ConstValue::Int(i)) => match i.checked_neg() {
                        Some(v) => Some(ConstValue::Int(v)),
                        None => {
                            self.error("integer overflow in constant expression", e.span);
                            None
                        }
                    },
                    (UnOp::Neg, ConstValue::Float(f)) => Some(ConstValue::Float(-f)),
                    (UnOp::Not, ConstValue::Bool(b)) => Some(ConstValue::Bool(!b)),
                    (op, v) => {
                        self.error(
                            format!(
                                "unary `{}` cannot be applied to `{}` in a constant expression",
                                op.as_str(),
                                v.ty().display()
                            ),
                            e.span,
                        );
                        None
                    }
                }
            }
            ExprKind::Binary { op, lhs, rhs } => self.eval_const_binary(*op, lhs, rhs, e.span),
            other => {
                let what = match other {
                    ExprKind::Call { .. } | ExprKind::MethodCall { .. } => "a function call",
                    ExprKind::Array(_) | ExprKind::Dict(_) => "a container literal",
                    ExprKind::Interp(_) => "a string interpolation",
                    ExprKind::Closure { .. } => "a closure",
                    ExprKind::StructLit { .. } => "a struct literal",
                    ExprKind::Block(_)
                    | ExprKind::If { .. }
                    | ExprKind::Match { .. }
                    | ExprKind::While { .. }
                    | ExprKind::Loop { .. }
                    | ExprKind::For { .. } => "control flow",
                    ExprKind::Assign { .. } => "an assignment",
                    _ => "this expression",
                };
                self.const_not_allowed(what, e.span)
            }
        }
    }

    fn eval_const_binary(
        &mut self,
        op: BinOp,
        lhs: &Expr,
        rhs: &Expr,
        span: Span,
    ) -> Option<ConstValue> {
        let l = self.eval_const_expr(lhs)?;
        // `&&` / `||` 和运行期一样短路：`false && (1 / 0 == 0)` 不应报除零。
        if matches!(op, BinOp::And | BinOp::Or) {
            let ConstValue::Bool(lb) = l else {
                self.error(
                    format!(
                        "`{}` requires bool operands, found `{}`",
                        op.as_str(),
                        l.ty().display()
                    ),
                    span,
                );
                return None;
            };
            if op == BinOp::And && !lb {
                return Some(ConstValue::Bool(false));
            }
            if op == BinOp::Or && lb {
                return Some(ConstValue::Bool(true));
            }
            let r = self.eval_const_expr(rhs)?;
            return match r {
                ConstValue::Bool(rb) => Some(ConstValue::Bool(rb)),
                other => {
                    self.error(
                        format!(
                            "`{}` requires bool operands, found `{}`",
                            op.as_str(),
                            other.ty().display()
                        ),
                        span,
                    );
                    None
                }
            };
        }
        let r = self.eval_const_expr(rhs)?;
        match op {
            BinOp::Add => match (l.clone(), r.clone()) {
                (ConstValue::Int(a), ConstValue::Int(b)) => match a.checked_add(b) {
                    Some(v) => Some(ConstValue::Int(v)),
                    None => {
                        self.error("integer overflow in constant expression", span);
                        None
                    }
                },
                (ConstValue::Str(mut a), ConstValue::Str(b)) => {
                    a.push_str(&b);
                    Some(ConstValue::Str(a))
                }
                (a, b) if a.ty().is_numeric() && b.ty().is_numeric() => {
                    Some(ConstValue::Float(const_num(&a) + const_num(&b)))
                }
                _ => self.const_op_mismatch(op, &l, &r, span),
            },
            BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem => {
                let (a, b) = match (l.clone(), r.clone()) {
                    (ConstValue::Int(a), ConstValue::Int(b)) => {
                        let out = match op {
                            BinOp::Sub => a.checked_sub(b),
                            BinOp::Mul => a.checked_mul(b),
                            BinOp::Div => {
                                if b == 0 {
                                    self.error("division by zero in constant expression", span);
                                    return None;
                                }
                                a.checked_div(b)
                            }
                            BinOp::Rem => {
                                if b == 0 {
                                    self.error("remainder by zero in constant expression", span);
                                    return None;
                                }
                                a.checked_rem(b)
                            }
                            _ => unreachable!(),
                        };
                        return match out {
                            Some(v) => Some(ConstValue::Int(v)),
                            None => {
                                self.error("integer overflow in constant expression", span);
                                None
                            }
                        };
                    }
                    (a, b) if a.ty().is_numeric() && b.ty().is_numeric() => {
                        (const_num(&a), const_num(&b))
                    }
                    _ => return self.const_op_mismatch(op, &l, &r, span),
                };
                if matches!(op, BinOp::Div | BinOp::Rem) && b == 0.0 {
                    self.error(
                        if op == BinOp::Div {
                            "division by zero in constant expression"
                        } else {
                            "remainder by zero in constant expression"
                        },
                        span,
                    );
                    return None;
                }
                let v = match op {
                    BinOp::Sub => a - b,
                    BinOp::Mul => a * b,
                    BinOp::Div => a / b,
                    BinOp::Rem => a % b,
                    _ => unreachable!(),
                };
                Some(ConstValue::Float(v))
            }
            BinOp::Eq | BinOp::Ne => {
                let eq = match (&l, &r) {
                    (ConstValue::Int(a), ConstValue::Int(b)) => a == b,
                    (ConstValue::Float(a), ConstValue::Float(b)) => a == b,
                    (a, b) if a.ty().is_numeric() && b.ty().is_numeric() => {
                        const_num(a) == const_num(b)
                    }
                    (ConstValue::Bool(a), ConstValue::Bool(b)) => a == b,
                    (ConstValue::Str(a), ConstValue::Str(b)) => a == b,
                    (ConstValue::None, ConstValue::None) => true,
                    _ => return self.const_op_mismatch(op, &l, &r, span),
                };
                Some(ConstValue::Bool(if op == BinOp::Eq { eq } else { !eq }))
            }
            BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
                let ord = match (&l, &r) {
                    (ConstValue::Str(a), ConstValue::Str(b)) => a.cmp(b),
                    (a, b) if a.ty().is_numeric() && b.ty().is_numeric() => {
                        let (a, b) = (const_num(a), const_num(b));
                        a.partial_cmp(&b).unwrap_or(std::cmp::Ordering::Equal)
                    }
                    _ => return self.const_op_mismatch(op, &l, &r, span),
                };
                let out = match op {
                    BinOp::Lt => ord.is_lt(),
                    BinOp::Le => ord.is_le(),
                    BinOp::Gt => ord.is_gt(),
                    BinOp::Ge => ord.is_ge(),
                    _ => unreachable!(),
                };
                Some(ConstValue::Bool(out))
            }
            BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor | BinOp::Shl | BinOp::Shr => {
                let (ConstValue::Int(a), ConstValue::Int(b)) = (l.clone(), r.clone()) else {
                    return self.const_op_mismatch(op, &l, &r, span);
                };
                let out = match op {
                    BinOp::BitAnd => Some(a & b),
                    BinOp::BitOr => Some(a | b),
                    BinOp::BitXor => Some(a ^ b),
                    BinOp::Shl if (0..64).contains(&b) => a.checked_shl(b as u32),
                    BinOp::Shr if (0..64).contains(&b) => a.checked_shr(b as u32),
                    _ => None,
                };
                match out {
                    Some(v) => Some(ConstValue::Int(v)),
                    None => {
                        self.error("invalid shift amount in constant expression", span);
                        None
                    }
                }
            }
            BinOp::And | BinOp::Or => unreachable!(),
        }
    }

    /// 这个名字是不是宿主导出的句柄类型（`#[rua::handle]`）。
    ///
    /// 句柄能当类型名写，但不能字面量构造 —— 对象在 Rust 那边。
    fn is_handle(&self, name: &str) -> bool {
        self.known.handles.contains(short_name(name))
    }

    /// 解析标注位置上的类型引用：先查名字是否存在，再展开别名。
    ///
    /// 顺序有意义：**先查名字**，这样 `p: Piont` 报的是"未定义的类型 Piont"，
    /// 而不是被展开成一个空的 `Named("Piont")` 悄悄放行。
    fn resolve_ref(&mut self, r: &TypeRef) -> TyRef {
        let q = self.qualify_ref(r);
        crate::check_type_ref(self.known, &q, &mut self.diags);
        let al = self.aliases;
        TyRef::resolve(&q, al)
    }

    /// 把类型引用里的名字换成**限定名**（`geo::Vec2`、`a::Point`）。
    ///
    /// 逐级回退，像作用域查找：
    /// `geo::a::mk` 里写 `Point` → 试 `geo::a::Point` → `geo::Point` → 放弃。
    /// 单文件（模块名空）时最后一项就是裸名 `Point`，行为与以前一致。
    fn qualify_ref(&self, r: &TypeRef) -> TypeRef {
        let mut out = r.clone();
        out.name = self.qualify(&r.name);
        out.args = r.args.iter().map(|a| self.qualify_ref(a)).collect();
        if let Some(sig) = &r.fn_sig {
            out.fn_sig = Some(Box::new(rua_syntax::ast::FnTypeRef {
                params: sig.params.iter().map(|p| self.qualify_ref(p)).collect(),
                ret: sig.ret.as_ref().map(|t| self.qualify_ref(t)),
            }));
        }
        out
    }

    /// 一个名字的限定形式。带 `::` 的按写出来的算（用户显式给了路径）。
    fn qualify(&self, name: &str) -> String {
        qualify_name(name, &self.module, &self.current, self.symbols, self.known)
    }

    fn resolve_opt(&mut self, r: &Option<TypeRef>) -> TyRef {
        match r {
            Some(t) => self.resolve_ref(t),
            // 未标注 = "我什么都没说"（ADR-030）：类型任意，空性也任意。
            None => TyRef::unannotated(),
        }
    }

    /// 两个具名类型是不是同一个。
    ///
    /// 只比末段：`game::Player` 与 `Player` 视为同一个（与全仓库既有的
    /// 末段比对约定一致）。跨模块同名不同 struct 会被误判相等 —— v1 接受，
    /// 真正可靠的比较要 `TypeId`，那是 emit 阶段的事。
    /// 两个具名类型是不是同一个。
    ///
    /// 两边都带模块（`geo::Vec2`）时按全名比 —— 两个模块的同名 struct 不再
    /// 被当成同一个（ADR-023）。任一方没有模块前缀（字段类型、外部未知类型）
    /// 时退回末段比：那是"还没拿到限定名"的兜底，不是设计。
    fn same_named(&self, a: &str, b: &str) -> bool {
        if a == b {
            return true;
        }
        if !a.contains("::") || !b.contains("::") {
            return last_seg(a) == last_seg(b);
        }
        false
    }

    fn struct_fields(&self, name: &str) -> Option<&Vec<crate::FieldInfo>> {
        if let Some(s) = self.symbols.structs.get(name) {
            return Some(&s.fields);
        }
        let short = last_seg(name);
        if let Some(s) = self.symbols.structs.get(short) {
            return Some(&s.fields);
        }
        // 跨模块：`geo1::Vec2` 的字段在外部表里（全名优先，裸名兜底）
        if let Some(f) = self.external.fields.get(name) {
            return Some(f);
        }
        if let Some(f) = self.external.fields.get(short) {
            return Some(f);
        }
        // 末段唯一匹配：`mod geo { struct Point }` 注册的 key 是 `geo::Point`，
        // 而源码里写的是 `Point`。多个模块同名时返回 None —— 不猜。
        let mut hit: Option<&Vec<crate::FieldInfo>> = None;
        for (k, v) in &self.symbols.structs {
            if last_seg(k) == short {
                if hit.is_some() {
                    return None;
                }
                hit = Some(&v.fields);
            }
        }
        hit
    }

    /// 期望的位置上写的是不是一个 trait 名。
    fn is_known_trait(&self, name: &str) -> bool {
        self.known.is_trait(name)
    }

    fn function(&mut self, f: &FnDecl, key: String, self_ty: Option<&str>) {
        let Some(body) = &f.body else { return };
        // `key` 形如 `geo::a::mk`：`qualify` 靠它找 mod 前缀作用域
        self.current = key.clone();
        // `await` 的合法性只看这一位。同步函数也要显式写回 false ——
        // 上一个函数是 async 时不能把它漏下来。
        self.in_async = f.is_async;

        let ret = self.resolve_opt(&f.ret);
        // `impl X { fn m(self) }` 里 `self` 无标注，但类型是确定的：就是 `X`。
        // 不绑它，方法体里 `self.field` 一路推成 `any`，整条链的检查全泄掉。
        let self_full =
            self_ty.map(|t| qualify_name(t, &self.module, &self.current, self.symbols, self.known));
        let mut params: Vec<LocalTy> = Vec::new();
        for p in &f.params {
            let ty = match (&self_full, p.ty.is_some(), p.name.as_str()) {
                (Some(full), false, "self") => {
                    // 具名类型保留限定名；内建类型（`impl int`，收集阶段已经报过错）
                    // 要落回真实类型，否则 `self + self` 一路推成未知，级联出一堆
                    // "这里推不出类型"的噪音，盖住真正的那条。
                    let short = full.rsplit("::").next().unwrap_or(full);
                    TyRef::new(match Ty::from_name(short) {
                        Ty::Named(_) => Ty::Named(full.clone()),
                        builtin => builtin,
                    })
                }
                _ => self.resolve_opt(&p.ty),
            };
            params.push(LocalTy {
                name: p.name.clone(),
                ty,
                annotated: p.ty.is_some() || p.name == "self",
                span: p.span,
            });
        }

        let mut fns = FnScope {
            owner: self,
            scopes: vec![HashMap::new()],
            locals: Vec::new(),
            ret: ret.clone(),
            return_tys: Vec::new(),
        };
        for p in &params {
            fns.define(p.name.clone(), p.ty.clone(), p.annotated, p.span);
        }
        let tail = fns.block(body);
        // 尾表达式就是返回值（§2.8）：类型必须对得上。
        //
        // 只在"尾表达式确实产出值"时验：
        // - 尾是 `return …` / `print(…)` 这类 `None` 值表达式 → 交给 `check_returns`，
        //   这里再报一次就是重复；
        // - 没有尾表达式（末尾是 `let`）同理。
        if let Some(last) = last_value_expr(body) {
            if tail.ty != Ty::None {
                let want = ret.clone();
                fns.check_value(&tail, &want, last.span, "function return value");
            } else if matches!(last.kind, ExprKind::Lit(rua_syntax::lexer::Lit::None)) {
                // 尾表达式**就是 `None`**，而返回类型不是 `None` —— 这是写错了。
                //
                // 上面那个 `tail.ty != Ty::None` 是为了不重复报"末尾表达式后面有 `;`"，
                // 但它把 `fn f() -> int { None }` 也一起放过了：静态通过，运行期
                // 撞"标注是 `int`，实际是 `None`"。循环当尾表达式
                // （`loop { return 3 }`）也走这一支，那种是真不落空的，不能报。
                if !ret.nullable
                    && !matches!(ret.ty, Ty::None | Ty::Dynamic | Ty::Never)
                {
                    fns.owner.error(
                        format!(
                            "function return value type mismatch: expected {} (non-null), found `None`",
                            ret.ty.display()
                        ),
                        last.span,
                    );
                }
            }
        }
        let locals = std::mem::take(&mut fns.locals);
        drop(fns);

        self.table.insert(FnTypes {
            name: key,
            params,
            locals,
            ret,
            tail: tail.ty,
        });
    }

    /// 查 enum 的完整变体表：本模块 → 外部表（依赖模块 / 标准库）。
    ///
    /// 和 `struct_fields` 同一套顺序：全名 → 裸名 → 外部全名 → 外部裸名 →
    /// 末段唯一匹配。
    fn enum_info(&self, name: &str) -> Option<&EnumInfo> {
        if let Some(e) = self.symbols.enums.get(name) {
            return Some(e);
        }
        let short = last_seg(name);
        if let Some(e) = self.symbols.enums.get(short) {
            return Some(e);
        }
        if let Some(e) = self.external.enums.get(name) {
            return Some(e);
        }
        if let Some(e) = self.external.enums.get(short) {
            return Some(e);
        }
        let mut hit: Option<&EnumInfo> = None;
        for (k, v) in &self.symbols.enums {
            if last_seg(k) == short {
                if hit.is_some() {
                    return None;
                }
                hit = Some(v);
            }
        }
        hit
    }

    /// `Result::Ok` → `(enum 全名, 变体)`；不是 enum 变体就 `None`。
    ///
    /// 返回 owned：外部表的键和变体分属两张 `HashMap`，借出来要绕开
    /// 生命周期，编译期克隆一次不值得省。
    fn enum_variant(&self, enum_name: &str, variant: &str) -> Option<(String, VariantInfo)> {
        if let Some((k, v)) = self.symbols.enum_variant(enum_name, variant) {
            return Some((k.to_string(), v.clone()));
        }
        let short = last_seg(enum_name);
        // 裸名优先：源码里写的就是短名，报错信息也用得到它
        if let Some(info) = self.external.enums.get(short)
            && let Some(v) = info.variant(variant)
        {
            return Some((short.to_string(), v.clone()));
        }
        self.external
            .enums
            .iter()
            .find(|(k, _)| last_seg(k) == short)
            .and_then(|(k, info)| info.variant(variant).map(|v| (k.clone(), v.clone())))
    }

    /// 已知类型名时取 struct 字段类型。**字段不存在就报**（以前静默返回
    /// `Dynamic`，于是 `p.xx` 拼错也要等运行期才炸）。
    fn field_type(&mut self, ty: &Ty, field: &str, span: Span) -> Ty {
        let Ty::Named(name) = ty else {
            return Ty::Dynamic;
        };
        // 先取再报：`struct_fields` 借 `&self`，`error` 要 `&mut self`，不能同时
        let found = self.struct_fields(name).map(|fields| {
            fields
                .iter()
                .find(|f| f.name == field)
                .map(|f| f.ty.clone())
        });
        match found {
            Some(Some(t)) => {
                let al = self.aliases;
                TyRef::resolve(&t, al).ty
            }
            Some(None) => {
                self.error(
                    format!(
                        "struct `{}` has no field `{}`",
                        last_seg(name),
                        field
                    ),
                    span,
                );
                Ty::Dynamic
            }
            // 不是本模块已知 struct（trait 对象 / 外部类型）：不猜。
            // enum 是唯一的例外：它的载荷字段能读，但静态一律 Dynamic。
            //
            // 同一时刻只有一个变体活跃：`Quit` 的 `x` 槽是 None。若静态给出
            // `int`，`p.x * 10` 会在 `p` 是 Quit 时按整数快路径崩，等于把
            // "用户忘了判 tag"藏进运行期。半强类型的规矩是"标了才管"，
            // 这里推不出来就不标。
            None => {
                let in_enum = self.enum_info(name).map(|info| {
                    info.variants.iter().any(|v| {
                        (0..v.shape.arity())
                            .any(|i| v.shape.field_name(i).as_deref() == Some(field))
                    })
                });
                match in_enum {
                    Some(true) => Ty::Dynamic,
                    Some(false) => {
                        self.error(
                            format!("enum `{}` has no field `{}`", last_seg(name), field),
                            span,
                        );
                        Ty::Dynamic
                    }
                    None => Ty::Dynamic,
                }
            }
        }
    }

    fn struct_field_tys(&self, name: &str) -> Option<Vec<(String, TyRef)>> {
        let fields = self.struct_fields(name)?;
        Some(
            fields
                .iter()
                .map(|f| (f.name.clone(), TyRef::resolve(&f.ty, self.aliases)))
                .collect(),
        )
    }

    /// 找方法的签名。两级查找：
    ///
    /// 1. `impl 目标 { fn 方法 }`（固有方法、以及 trait 实现里那份）
    /// 2. 落空且目标是 trait 名时，用 **trait 声明**里的签名
    ///
    /// 第 2 级是为了 `impl Shape` 形参和 trait 对象：`s.area()` 的接收者静态类型
    /// 是 `Named("Shape")`，`symbols.impls` 里没有 target 为 `Shape` 的项，
    /// 以前只能落到 `Dynamic`。trait 声明里明明写了 `-> int`，没理由不用。
    ///
    /// `target` 用末段比对（`game::entity::Player` 与 `Player` 是一回事），
    /// 与 §3.6.1 的 trait 检查同一套约定。
    fn method_sig(&self, target: &str, method: &str) -> Option<MethodSig> {
        let want = target.rsplit("::").next().unwrap_or(target);
        if let Some(m) = self
            .symbols
            .impls
            .iter()
            .filter(|i| i.target.rsplit("::").next().unwrap_or(&i.target) == want)
            .flat_map(|i| i.methods.iter())
            .find(|m| m.name == method)
        {
            return Some(m.clone());
        }
        // 跨模块：`geo2::Vec2` 的 `tag` 在外部表里（全名优先，裸名兜底）
        if let Some(m) = self.external.methods.get(&format!("{target}::{method}")) {
            return Some(m.clone());
        }
        if let Some(m) = self.external.methods.get(&format!("{want}::{method}")) {
            return Some(m.clone());
        }
        // trait 声明：本模块先查，再查外部表（`use b::Shape;` 的情况）
        let want_short = Some(want);
        self.symbols
            .traits
            .iter()
            .find(|(n, _)| n.as_str() == target || n.rsplit("::").next() == want_short)
            .map(|(_, t)| t)
            .or_else(|| {
                self.external
                    .traits
                    .iter()
                    .find(|(n, _)| n.as_str() == target || n.rsplit("::").next() == want_short)
                    .map(|(_, t)| t)
            })
            .and_then(|t| t.methods.iter().find(|m| m.name == method))
            .cloned()
    }
}

/// 内建函数的返回类型（参数一律 `any`，只标返回）。
fn builtin_call_ret(name: &str) -> Option<Ty> {
    Some(match name {
        "to_int" => Ty::Int,
        "to_float" => Ty::Float,
        "to_string" => Ty::Str,
        // `panic` 永不返回：`match` 的兜底分支不该把整体拖成 `any`（ADR-027）
        "panic" => Ty::Never,
        _ => return None,
    })
}

/// 带路径的内建（`reflect::name(x)`）：名字是 `a::b` 形状，但它是内建不是方法。
///
/// 没有 `reflect::implements`：ADR-027 删了它，能力判断改走 `match` 的类型模式。
/// 内建类型名（声明 `builtin_methods` 用的键）。
///
/// `join` 挂在 `array` 上（`parts.join("-")`），其余字符串方法挂在 `string` 上。
fn builtin_ty_name(ty: &Ty) -> Option<&'static str> {
    match ty {
        Ty::Str => Some("string"),
        Ty::Array | Ty::ArrayOf(_) => Some("array"),
        // 列组（ADR-090）：方法全在 VM 里，`builtin_methods` 没有它的条目 ——
        // 给个名字只为让"没有这个方法"能说出是哪个类型。
        Ty::ColumnOf(_) => Some("column"),
        // `int` 的方法（ADR-043）。`float` 只用来**说清楚"没有这个方法"** ——
        // 它还没有任何方法，但 `1.5.abs()` 该在编译期被点名，而不是留到
        // 运行期说"宿主没挂实现"。`number` 不给：int 与 float 不是同一批方法。
        Ty::Int => Some("int"),
        Ty::Float => Some("float"),
        _ => None,
    }
}

fn builtin_path_ret(full: &str) -> Option<Ty> {
    Some(match full {
        "reflect::type_of" => Ty::Type,
        "reflect::name" => Ty::Str,
        "reflect::fields" => Ty::ArrayOf(Box::new(Ty::Str)),
        "reflect::get" => Ty::Dynamic,
        _ => return None,
    })
}

/// 字面量里多个元素的公共类型：全相同（或互相兼容）取它，否则 `Dynamic`。
///
/// 用来给 `[...]` 和 `#{...}` 定元素类型 —— 定了它，下标取值、下标的赋值、
/// `push` 的实参就都有静态类型可查，不再一路 `any` 漏到底。
fn common_ty(acc: Option<Ty>, t: Ty) -> Option<Ty> {
    match acc {
        None => Some(t),
        Some(prev) => {
            if prev == t {
                Some(prev)
            } else if prev == Ty::Never {
                // `never` 让位：`match` 的 `_ => panic(...)` 不污染整体类型
                Some(t)
            } else if t == Ty::Never {
                Some(prev)
            } else if prev.compatible(&t)
                && !matches!(prev, Ty::Dynamic)
                && !matches!(t, Ty::Dynamic)
            {
                Some(prev)
            } else {
                Some(Ty::Dynamic)
            }
        }
    }
}

/// 这个模式是不是"什么都收"的兜底分支。
///
/// `_` 和 `v` 显然是。struct 解构里只要**没有写常量**、也不缺字段（`..` 或全列），
/// 同样覆盖这个类型的全部值 —— `Point { .. }` 和 `Point { x, y }` 都是。
fn is_catch_all(p: &rua_syntax::ast::Pattern) -> bool {
    use rua_syntax::ast::PatternKind;
    match &p.kind {
        PatternKind::Wild | PatternKind::Binding(_) => true,
        PatternKind::Or(items) => items.iter().any(is_catch_all),
        // `P { .. }`、`P { x, y }` 都覆盖全部值：不写常量就等于不设限。
        // 字段漏写由解构本身报错（`..` 之外必须列全），不归这里管。
        PatternKind::Struct { fields, .. } => fields.iter().all(|f| match &f.pat {
            None => true,
            Some(p) => is_catch_all(p),
        }),
        _ => false,
    }
}

/// 把 `Msg::Quit` / `geometry::Msg::Quit` 拆成 `("Msg"` / `"geometry::Msg"`, `"Quit"`)。
///
/// **最后一段是变体，前面所有段是 enum 名**（可能带模块前缀）。段数不足 2
/// 返回 `None` —— 单段大写名是类型模式，不是变体。
///
/// 用 `::` 连接：`Symbols::enums` 的 key 与 `short_name` 都按 `::` 切分。
fn variant_path(path: &rua_syntax::ast::Path) -> Option<(String, &str)> {
    let n = path.segments.len();
    if n < 2 {
        return None;
    }
    Some((path.segments[..n - 1].join("::"), path.segments[n - 1].as_str()))
}

/// 变体的"引用"：多段按原样拆；单段只在 `Result` 上认（`Ok` / `Err`）。
///
/// `Ok(v)` / `Err(e)` 是 prelude 里的裸名，不用 `use`、也不用写 `Result::`。
/// 别的单段名字（`Point`）拿去查 `Result` 自然查不到，行为与改之前一致。
fn variant_ref(path: &rua_syntax::ast::Path) -> Option<(String, &str)> {
    if path.segments.len() == 1 {
        return Some(("Result".to_string(), path.segments[0].as_str()));
    }
    variant_path(path)
}

/// 一个模式在某个 enum 上覆盖到多少变体。
enum Coverage {
    /// 全覆盖：`_`、`v`，或或模式里含一个全覆盖的。
    All,
    /// 只覆盖这几个 tag（可能是空集）。
    Partial(Vec<u32>),
}

/// 路径是不是这个 enum 的变体，是就返回 tag。
///
/// 只看**末段**：前面几段是 enum 的名字（`Msg::Quit`、`m::E::A`、
/// `result::Result::Ok` 都算），段数不设上限 —— enum 可能定义在别的模块里。
///
/// 单段也能中：`Ok` / `Err` 是 prelude 里的裸名，`match r { Ok(v) => .. }`
/// 不用写 `Result::`。单段小写 `q` 在语法层是 `Binding` 走不到这里；
/// 单段大写 `Point` 是 struct 名，只有它正好是某个 enum 的变体名才会命中，
/// 而那时 `match` 的 scrutinee 也是那个 enum，不会误判。
fn variant_tag(path: &rua_syntax::ast::Path, variants: &[(String, u32)]) -> Option<u32> {
    let last = path.segments.last()?;
    variants
        .iter()
        .find(|(n, _)| n == last)
        .map(|(_, t)| *t)
}

/// 这个模式在 enum 上覆盖到哪些变体。
///
/// 载荷里带常量或子模式（`Move(0, b)`）只算"部分覆盖" —— 它盖不住整个变体，
/// 所以既不能凑穷尽，也不算重复分支。
fn enum_coverage(p: &rua_syntax::ast::Pattern, variants: &[(String, u32)]) -> Coverage {
    use rua_syntax::ast::PatternKind;
    match &p.kind {
        PatternKind::Wild | PatternKind::Binding(_) => Coverage::All,
        PatternKind::Or(items) => {
            let mut tags = Vec::new();
            for it in items {
                match enum_coverage(it, variants) {
                    Coverage::All => return Coverage::All,
                    Coverage::Partial(t) => tags.extend(t),
                }
            }
            Coverage::Partial(tags)
        }
        PatternKind::Path(path) => {
            Coverage::Partial(variant_tag(path, variants).into_iter().collect())
        }
        PatternKind::Variant { path, items } => {
            match variant_tag(path, variants) {
                Some(t) if items.iter().all(is_catch_all) => Coverage::Partial(vec![t]),
                _ => Coverage::Partial(Vec::new()),
            }
        }
        PatternKind::Struct { path, fields, .. } => {
            match variant_tag(path, variants) {
                Some(t) if fields.iter().all(|f| f.pat.as_ref().is_none_or(is_catch_all)) => {
                    Coverage::Partial(vec![t])
                }
                _ => Coverage::Partial(Vec::new()),
            }
        }
        _ => Coverage::Partial(Vec::new()),
    }
}

/// 块尾的无分号值语句（它就是块的值）。
fn last_value_expr(body: &Block) -> Option<&Expr> {
    match body.stmts.last() {
        Some(Stmt::Value { expr, semi: false }) => Some(expr),
        _ => None,
    }
}

/// 单函数推导上下文。
struct FnScope<'a, 'b> {
    owner: &'b mut Infer<'a>,
    /// 变量名 → (类型, 是否标注过)。
    ///
    /// `annotated` 是赋值的分水岭（ADR-030）：标注过的变量是**契约**，赋错类型
    /// 报错；未标注的只是**暂定类型**，赋值时按 `join_ty` 放宽，永不报错。
    scopes: Vec<HashMap<String, (TyRef, bool)>>,
    locals: Vec<LocalTy>,
    ret: TyRef,
    /// 当前函数 / 闭包里显式 `return` 的值类型（按出现顺序收集，供未标注
    /// 闭包推导返回类型；嵌套闭包会 swap 掉外层的这一份）。
    return_tys: Vec<TyRef>,
}

/// 两个类型合并成一个更宽的类型（ADR-030 的"赋值即变宽"）。
///
/// - 同类型：不变，只在任一方可空时沾上可空；
/// - 一方是 `None`：另一边加 `?`（`string` + `None` → `string?`）；
/// - 跨类型：退成 `any?`（`string` + `int` → `any?`）。
///
/// 为什么不是 `any`：`any` 是"非空任意值"（ADR-030 第二步），给人 `any` 会让
/// 之后写 `x?` 变成编译错误 —— 明明是脚本里最松的变量，反而更受限。
fn join_ty(a: &TyRef, b: &TyRef) -> TyRef {
    let nullable = a.nullable || b.nullable;
    if a.ty == b.ty {
        return TyRef {
            ty: a.ty.clone(),
            nullable,
        };
    }
    match (&a.ty, &b.ty) {
        (Ty::None, t) | (t, Ty::None) => TyRef {
            ty: t.clone(),
            nullable: true,
        },
        _ => TyRef {
            ty: Ty::Dynamic,
            nullable,
        },
    }
}

impl FnScope<'_, '_> {
    /// `use std::math;` 之后源码里写 `math::sqrt`，但外部表里存的是
    /// `std.math::sqrt`（逻辑名点分隔）。不展开别名就查不到签名，
    /// 返回类型一路 `any`、参数也不检查 —— 实测 `math::sqrt("x")` 编译通过。
    fn expand_module_alias(&self, name: &str) -> Option<String> {
        let (head, rest) = name.split_once("::")?;
        let imp = self
            .owner
            .symbols
            .imports
            .iter()
            .find(|i| i.binds_module && i.module.last().is_some_and(|s| s == head))?;
        // 外部表里的全名用 `::` 连（`std::string::split`），与源码写法一致
        Some(format!("{}::{}", imp.module.join("::"), rest))
    }

    /// 单段函数名按当前作用域解析：`mod math { fn quad() { double() } }`
    /// 里 `double` 是 `math::double`（`mod` 内联后函数名带前缀）。
    fn resolve_fn(&self, name: &str) -> Option<FnSig> {
        let expanded = self.expand_module_alias(name);
        for cand in [Some(name), expanded.as_deref()].into_iter().flatten() {
            if let Some(s) = self.owner.symbols.function(cand) {
                return Some(s.clone());
            }
            if let Some(s) = self.owner.external.fns.get(cand) {
                return Some(s.clone());
            }
        }
        let mut cur = self.owner.current.clone();
        while let Some(pos) = cur.rfind("::") {
            cur.truncate(pos);
            let full = format!("{cur}::{name}");
            if let Some(s) = self.owner.symbols.function(&full) {
                return Some(s.clone());
            }
            if let Some(s) = self.owner.external.fns.get(&full) {
                return Some(s.clone());
            }
        }
        // 还找不到就当作本模块的子模块里的项：`b::g` 在模块 `a` 里是 `a::b::g`
        let full = format!("{}::{}", self.owner.module, name);
        if let Some(s) = self.owner.symbols.function(&full) {
            return Some(s.clone());
        }
        self.owner.external.fns.get(&full).cloned()
    }

    /// 按声明查一次静态调用：实参个数、逐位类型、返回类型。
    /// 调用点的返回类型。`async fn` 给的是 `Future<ret>`，不是 `ret`（ADR-067）——
    /// 这是全语言**唯一**产生 `Ty::Future` 的地方，`await` 是唯一消掉它的地方。
    fn call_sig(
        &mut self,
        sig: &FnSig,
        name: &str,
        args: &[Expr],
        arg_tys: &[TyRef],
        span: Span,
    ) -> TyRef {
        let ret = self.call_sig_plain(sig, name, args, arg_tys, span);
        if sig.is_async {
            return TyRef::new(Ty::Future(Box::new(ret.ty)));
        }
        ret
    }

    fn call_sig_plain(
        &mut self,
        sig: &FnSig,
        name: &str,
        args: &[Expr],
        arg_tys: &[TyRef],
        span: Span,
    ) -> TyRef {
        if sig.params.len() != args.len() {
            self.owner.error(
                format!(
                    "function `{name}` takes {} argument(s), got {}",
                    sig.params.len(),
                    args.len()
                ),
                span,
            );
            return TyRef::new(Ty::Dynamic);
        }
        // 类型名按**声明处**的作用域解析：`mod a { fn mk() -> Point }` 里的
        // `Point` 是 `a::Point`。拿调用点的 `current` 解析会把外层同名类型抢过来。
        let saved = std::mem::replace(&mut self.owner.current, name.to_string());
        for (i, a) in args.iter().enumerate() {
            let Some(pt) = &sig.params[i].ty else { continue };
            if pt.is_dyn {
                // `impl Shape` 是约束：具名类型才查，其余放行
                self.impl_bound(&pt.name, &arg_tys[i], a.span);
            } else {
                // 只展开、不复查名字：声明处已经报过"未定义类型"，
                // 每个调用点再报一次只是噪音
                let q = self.owner.qualify_ref(pt);
                let al = self.owner.aliases;
                let want = TyRef::resolve(&q, al);
                let got = self.adopt_empty_literal(&arg_tys[i], a, &want);
                self.check_value(&got, &want, a.span, "argument");
            }
        }
        let ret = match &sig.ret {
            Some(r) => {
                let q = self.owner.qualify_ref(r);
                let al = self.owner.aliases;
                TyRef::resolve(&q, al)
            }
            None => TyRef::new(Ty::Dynamic),
        };
        self.owner.current = saved;
        ret
    }

    fn define(&mut self, name: String, ty: TyRef, annotated: bool, span: Span) {
        let _ = span;
        if let Some(top) = self.scopes.last_mut() {
            top.insert(name, (ty, annotated));
        }
    }

    /// 记一条 JIT 标注（未标注变量也记，值来自推导）。
    fn record_local(&mut self, name: String, ty: TyRef, annotated: bool, span: Span) {
        self.locals.push(LocalTy {
            name,
            ty,
            annotated,
            span,
        });
    }

    fn lookup(&self, name: &str) -> TyRef {
        for scope in self.scopes.iter().rev() {
            if let Some((t, _)) = scope.get(name) {
                return t.clone();
            }
        }
        TyRef::new(Ty::Dynamic)
    }

    /// 这个名字是不是"标注过的变量"。找不到就当没标注（导入项 / 全局）。
    fn is_annotated(&self, name: &str) -> bool {
        for scope in self.scopes.iter().rev() {
            if let Some((_, a)) = scope.get(name) {
                return *a;
            }
        }
        false
    }

    /// 未标注变量的赋值：把变量类型放宽，不报错。
    ///
    /// 标注过的变量直接返回 —— 那条路交给 `check_value` 报错。
    fn widen_local(&mut self, name: &str, got: &TyRef) {
        for scope in self.scopes.iter_mut().rev() {
            if let Some((t, annotated)) = scope.get_mut(name) {
                if *annotated {
                    return;
                }
                *t = join_ty(t, got);
                return;
            }
        }
    }

    fn push(&mut self) {
        self.scopes.push(HashMap::new());
    }

    /// 展开别名并查名字（委托给 `Infer`：它才有别名表与已知类型表）。
    fn resolve_ref(&mut self, r: &TypeRef) -> TyRef {
        self.owner.resolve_ref(r)
    }

    fn resolve_opt(&mut self, r: &Option<TypeRef>) -> TyRef {
        self.owner.resolve_opt(r)
    }

    fn pop(&mut self) {
        self.scopes.pop();
    }

    /// 块的值的类型（§2.8）：末尾无分号的值语句才是块的值。
    fn block(&mut self, block: &Block) -> TyRef {
        self.push();
        let mut last = TyRef::new(Ty::None);
        for (idx, stmt) in block.stmts.iter().enumerate() {
            let is_last = idx + 1 == block.stmts.len();
            match stmt {
                Stmt::Let(l) => {
                    let declared = self.resolve_opt(&l.ty);
                    let value = self.expr(&l.value);
                    if l.ty.is_some() {
                        let value = self.adopt_empty_literal(&value, &l.value, &declared);
                        self.check_value(&value, &declared, l.value.span, "local variable");
                        self.record_local(l.name.clone(), declared.clone(), true, l.span);
                        self.define(l.name.clone(), declared, true, l.span);
                    } else {
                        // 未标注：按初值推类型，但只当**暂定类型**（ADR-030）。
                        // 推得出来就有静态反馈（`let c = "s"; take(c)` 能报），
                        // 赋值时再按 `join_ty` 放宽 —— 推导不构成契约。
                        // 推出来的类型仍记进 JIT 标注，两边省一次推断。
                        self.record_local(l.name.clone(), value.clone(), false, l.span);
                        self.define(l.name.clone(), value, false, l.span);
                    }
                    last = TyRef::new(Ty::None);
                }
                Stmt::Value { expr, semi } => {
                    let ty = self.expr(expr);
                    // `return` / `break` / `panic` 这种 never 表达式即使后面有
                    // 分号，也说明块走不到末尾；保留 `Never`，否则闭包
                    // `{ ...; return 0; }` 会被推成 `None` 并与 `-> int` 假冲突。
                    last = if is_last && (!*semi || ty.ty == Ty::Never) {
                        ty
                    } else {
                        TyRef::new(Ty::None)
                    };
                }
            }
        }
        self.pop();
        last
    }

    /// `f(args)` / `mod::f(args)` / `Msg::Move(args)` 的返回类型。
    ///
    /// 从 `expr` 里抽出来（原来 180 行）。这里只依赖"调用点能推出什么"的规则，
    /// 与其它表达式形式不共享局部状态 —— 抽出来之后，改调用规则不必在千行的
    /// `match` 里找位置。
    fn expr_call(&mut self, callee: &Expr, args: &[Expr], span: Span) -> TyRef {
        let arg_tys: Vec<TyRef> = args.iter().map(|a| self.expr(a)).collect();
        // 静态调用：多段是 `mod::f` 或 `类型::方法`，单段是函数/函数值/可调用对象
        let ExprKind::Path(p) = &callee.kind else {
            self.expr(callee);
            return TyRef::new(Ty::Dynamic);
        };
        if p.segments.len() >= 2 {
            // `mod` 内联后函数名就是 `math::double`，先按全名查函数表 ——
            // 以前一律当方法查 impl 表，`mod` 里的函数全落成动态。
            let full = p.segments.join("::");
            if let Some(sig) = self.resolve_fn(&full) {
                return self.call_sig(&sig, &full, args, &arg_tys, span);
            }
            // `Msg::Move(1, 2)`：enum 的载荷变体构造。
            //
            // 放在函数之后：用户真写了个 `mod Msg { fn Move }` 时，
            // 函数优先（和 `reflect::name` 的优先级规则一致）。
            if let Some((en, v)) = variant_path(p) {
                let hit = self
                    .owner
                    .enum_variant(&en, v)
                    .map(|(f, v)| (f, v.name, v.shape));
                if let Some((en_full, vname, shape)) = hit {
                    let q = format!("{en}::{vname}");
                    match &shape {
                        VariantShape::Unit => self.owner.error(
                            format!("`{q}` is an enum variant, not a function: write `{q}` without parentheses"),
                            span,
                        ),
                        VariantShape::Struct(_) => self.owner.error(
                            format!("`{q}` is a struct variant: construct it with `{q} {{ ... }}`"),
                            span,
                        ),
                        VariantShape::Tuple(_) => {
                            if shape.arity() != args.len() {
                                self.owner.error(
                                    format!(
                                        "`{q}` takes {} payload(s), got {}",
                                        shape.arity(),
                                        args.len()
                                    ),
                                    span,
                                );
                            } else {
                                for i in 0..shape.arity() {
                                    let Some(t) = shape.field_ty(i) else { continue };
                                    let want = TyRef::resolve(t, self.owner.aliases);
                                    self.check_value(
                                        &arg_tys[i], &want, args[i].span, "payload",
                                    );
                                }
                            }
                        }
                    }
                    return TyRef::new(Ty::Named(en_full));
                }
            }
            let method = p.last().to_string();
            let target = p.segments[p.segments.len() - 2].clone();
            if let Some(sig) = self.owner.method_sig(&target, &method) {
                // 带 self 的方法用 `类型::方法(接收者, ...)` 调用，
                // 所以显式实参数量要加上接收者
                let need = sig.arity + sig.has_self as usize;
                if need != args.len() {
                    self.owner.error(
                        format!(
                            "`{target}::{method}` takes {need} argument(s), got {}",
                            args.len()
                        ),
                        span,
                    );
                    return TyRef::new(Ty::Dynamic);
                }
                return TyRef::from_opt(&sig.ret);
            }
            // 内建：`reflect::name(x)` 是路径名，但返回类型固定
            if let Some(t) = builtin_path_ret(&full) {
                return TyRef::new(t);
            }
            return TyRef::new(Ty::Dynamic);
        }
        let name = p.last();
        // 局部变量里的函数值：`let f = |x| x + 1; f(1)` —— 形状是有的，
        // 就按形状查实参、取返回，别再当动态。
        let local_ft = match &self.lookup(name).ty {
            Ty::Func(Some(ft)) => Some(ft.clone()),
            _ => None,
        };
        if let Some(ft) = local_ft {
            if ft.params.len() != args.len() {
                self.owner.error(
                    format!(
                        "`{name}` takes {} argument(s), got {}",
                        ft.params.len(),
                        args.len()
                    ),
                    span,
                );
                return TyRef::new(Ty::Dynamic);
            }
            for (i, a) in args.iter().enumerate() {
                let want = TyRef::new(ft.params[i].clone());
                self.check_value(&arg_tys[i], &want, a.span, "argument");
            }
            return TyRef::new((*ft.ret).clone());
        }
        // 内建函数的返回类型是固定的（`to_int` 永远给 int）。
        // 少了这张表，`to_string(x)` 一路 `any`，外面每层检查都赔进去。
        // `Ok(v)` / `Err(e)`：`Result` 的两个变体，写裸名（prelude 里的名字）。
        //
        // 与 `Result::Ok(v)` 完全同构 —— 载荷检查、返回类型都走同一套，
        // 否则 `Ok(1)` 与 `Result::Ok(1)` 会推成两种类型。
        if let Some((full, info)) = self.owner.enum_variant("Result", name) {
            match &info.shape {
                VariantShape::Tuple(tys) if tys.len() == args.len() => {
                    for (i, t) in tys.iter().enumerate() {
                        let want = TyRef::resolve(t, self.owner.aliases);
                        let got = self.adopt_empty_literal(&arg_tys[i], &args[i], &want);
                        self.check_value(&got, &want, args[i].span, "payload");
                    }
                }
                VariantShape::Tuple(tys) => self.owner.error(
                    format!(
                        "`{name}` takes {} payload(s), got {}",
                        tys.len(),
                        args.len()
                    ),
                    span,
                ),
                _ => self.owner.error(
                    format!("`{name}` is an enum variant, not a function: write `{name}` without parentheses"),
                    span,
                ),
            }
            // 返回类型带上载荷：`Ok(3)` 静态就是 `Result<int>`、
            // `Err("x")` 就是 `Result<动态, string>`，于是 `match` 绑出来的
            // 载荷不用 `as`。另一侧不知道就留 `动态`。
            if short_name(&full) == "Result" {
                let payload = match arg_tys.first() {
                    Some(t) if !t.ty.is_dynamic() => t.ty.clone(),
                    _ => Ty::Dynamic,
                };
                let (ok, err) = if name == "Ok" {
                    (payload, Ty::Dynamic)
                } else {
                    (Ty::Dynamic, payload)
                };
                return TyRef::new(Ty::ResultOf(Box::new(ok), Box::new(err)));
            }
            return TyRef::new(Ty::Named(full));
        }
        if let Some(t) = builtin_call_ret(name) {
            return TyRef::new(t);
        }
        if let Some(sig) = self.resolve_fn(name) {
            return self.call_sig(&sig, name, args, &arg_tys, span);
        }
        // 可调用对象：`obj(...)` 编译成 `call` 方法调用，按它取返回类型
        if let Ty::Named(t) = self.lookup(name).ty.clone() {
            if let Some(sig) = self.owner.method_sig(&t, "call") {
                // 接收者是 `name` 自己，不占实参
                if sig.arity != args.len() {
                    self.owner.error(
                        format!(
                            "`{name}()` takes {} argument(s), got {}",
                            sig.arity,
                            args.len()
                        ),
                        span,
                    );
                    return TyRef::new(Ty::Dynamic);
                }
                return TyRef::from_opt(&sig.ret);
            }
        }
        // 内建 / 导入函数：不猜
        TyRef::new(Ty::Dynamic)
    }

    /// `a + b` 这类二元运算：先看运算符是否由 trait 提供。
    fn expr_binary(&mut self, e: &Expr) -> TyRef {
        let ExprKind::Binary { op, lhs, rhs } = &e.kind else {
            unreachable!("expr_binary only handles Binary")
        };
        use rua_syntax::ast::BinOp as B;
        let l = self.expr(lhs);
        let r = self.expr(rhs);
        match op {
            B::Add | B::Sub | B::Mul | B::Div | B::Rem => {
                // 左操作数实现了对应的运算符 trait（`impl Add for Vec2`）
                // 时，结果就是它自己 —— 这就是运算符重载的静态面。
                let tr = match op {
                    B::Add => "Add",
                    B::Sub => "Sub",
                    B::Mul => "Mul",
                    B::Div => "Div",
                    _ => "Rem",
                };
                if let Ty::Named(n) = &l.ty {
                    let short = n.rsplit("::").next().unwrap_or(n);
                    // 全图 impl 表：`impl` 写在别的模块也算数。签名早就由
                    // `check_one_impl` 按 trait 契约比过了，这里只认名字对。
                    let hit = self.owner.impls.iter().any(|(t, target)| {
                        t.as_deref().map(last_seg) == Some(tr) && last_seg(target) == short
                    });
                    if hit {
                        return TyRef::new(Ty::Named(n.clone()));
                    }
                }
                self.arithmetic(*op, &l, &r, e.span);
                if l.ty.is_dynamic() || r.ty.is_dynamic() {
                    return TyRef::new(Ty::Dynamic);
                }
                if *op == B::Add && l.ty == Ty::Str && r.ty == Ty::Str {
                    return TyRef::new(Ty::Str);
                }
                if l.ty == Ty::Float || r.ty == Ty::Float || l.ty == Ty::Number || r.ty == Ty::Number
                {
                    TyRef::new(Ty::Float)
                } else {
                    TyRef::new(Ty::Int)
                }
            }
            B::And | B::Or => {
                self.expect_bool(&l, lhs.span, "operand of `&&` / `||`");
                self.expect_bool(&r, rhs.span, "operand of `&&` / `||`");
                TyRef::new(Ty::Bool)
            }
            // 位运算只认 int（ADR-042）：`& | ^ << >>` 对 float 没有
            // 意义，也不做隐式截断 —— 那会把一个明确的类型错误变成
            // 一个悄悄丢掉小数的结果。
            B::BitAnd | B::BitOr | B::BitXor | B::Shl | B::Shr => {
                if !l.ty.is_dynamic() && l.ty != Ty::Int {
                    self.owner.error(
                        format!("left operand of `{}` must be int, found {}", op.as_str(), l.ty.display()),
                        lhs.span,
                    );
                }
                if !r.ty.is_dynamic() && r.ty != Ty::Int {
                    self.owner.error(
                        format!("right operand of `{}` must be int, found {}", op.as_str(), r.ty.display()),
                        rhs.span,
                    );
                }
                if l.ty.is_dynamic() || r.ty.is_dynamic() {
                    TyRef::new(Ty::Dynamic)
                } else {
                    TyRef::new(Ty::Int)
                }
            }
            _ => {
                self.comparable(&l, &r, *op, lhs.span);
                TyRef::new(Ty::Bool)
            }
        }
    }

    /// `recv.name(args)`：内建方法、impl 方法、结构化容器三路分派。
    fn expr_method_call(&mut self, e: &Expr) -> TyRef {
        let ExprKind::MethodCall { recv, name, args, .. } = &e.kind else {
            unreachable!("expr_method_call only handles MethodCall")
        };
        let r = self.expr(recv);
        let arg_tys: Vec<TyRef> = args.iter().map(|a| self.expr(a)).collect();
        // 内建类型上由 std 挂的方法（`"a,b".split(",")`、`parts.join("-")`）。
        //
        // 查表要放在 `container_method` **之前**：数组的 `join` 也是 std
        // 挂的，而 `container_method` 对表外的方法名会直接报"没有方法"。
        // 签名只能来自 `ExternalSymbols::builtin_methods`（`rua-std` 的
        // `declare` 填）；查不到就退回下面的老路径 —— 方法名写错由运行期
        // 报"没有这个方法"，和 array / dict 的分工一致。
        if let Some(ty_name) = builtin_ty_name(&r.ty)
            && let Some(sig) = self
                .owner
                .external
                .builtin_methods
                .get(&(ty_name.to_string(), name.to_string()))
        {
            return self.call_sig(sig, name, args, &arg_tys, e.span);
        }
        // 内建容器没有 descriptor，方法契约写在 VM 里，这边按元素/键值
        // 类型复述一份 —— `a.push("x")` 到 `array<int>` 要当场报。
        if matches!(
            r.ty,
            Ty::Array | Ty::ArrayOf(_) | Ty::Dict | Ty::DictOf(_, _) | Ty::ColumnOf(_)
        ) {
            return self.container_method(name, &arg_tys, args, recv, &r.ty);
        }
        // `string` / `int` 的方法**全部**由 std 挂（VM 里没有硬编码），
        // 走到这里就是"这个类型没有这个方法"。必须当场报：方法名是全局
        // 符号（`abs` 也是 `int` 的方法名），编译器那边认得出名字、
        // 认不出类型，放过去只会变成运行期的"宿主没挂这个实现"。
        if let Some(ty_name) = builtin_ty_name(&r.ty) {
            self.owner
                .error(format!("`{ty_name}` has no method `{name}`"), e.span);
            return TyRef::new(Ty::Dynamic);
        }
        // 接收者类型已知就查方法签名：返回类型与**实参**都能查。
        //
        // 实参这一半是补上的：以前只取返回类型，`a.add("x")`（`add` 要 `int`）
        // 一声不响地过。trait 声明里明明写了参数类型，就是契约。
        // `Result<T, E>` 的方法（`Display` 的 `fmt`、`to_string`）挂在
        // `Result` 那个 enum 上，载荷参数不参与查表。
        let target_owned;
        let target: Option<&str> = match &r.ty {
            Ty::Named(t) => Some(t),
            Ty::ResultOf(..) => {
                target_owned = "Result".to_string();
                Some(&target_owned)
            }
            _ => None,
        };
        if let Some(target) = target
            && let Some(sig) = self.owner.method_sig(target, name)
        {
            if arg_tys.len() != sig.arity {
                let span = args.last().map(|a| a.span).unwrap_or(recv.span);
                self.owner.error(
                    format!(
                        "`{name}` takes {} argument(s), got {}",
                        sig.arity,
                        arg_tys.len()
                    ),
                    span,
                );
            } else {
                for (i, got) in arg_tys.iter().enumerate() {
                    let Some(pt) = &sig.params[i] else { continue };
                    if pt.is_dyn {
                        self.impl_bound(&pt.name, got, args[i].span);
                    } else {
                        let al = self.owner.aliases;
                        let want = TyRef::resolve(pt, al);
                        let got = self.adopt_empty_literal(got, &args[i], &want);
                        self.check_value(&got, &want, args[i].span, "argument");
                    }
                }
            }
            return self.owner.resolve_opt(&sig.ret);
        }
        // 宿主挂在具名类型上的方法（`#[rua::impls]`）：脚本里没有 `impl`，
        // `method_sig` 查不到。签名在 `builtin_methods` 里，键是
        // `(类型名, 方法名)`。限定名与短名都试 —— `declare_builtin_method`
        // 只知道 `Vec2`，而这里的 `Ty::Named` 可能带模块前缀。
        if let Some(target) = target {
            let short = target.rsplit("::").next().unwrap_or(target);
            let hit = self
                .owner
                .external
                .builtin_methods
                .get(&(target.to_string(), name.to_string()))
                .or_else(|| {
                    self.owner
                        .external
                        .builtin_methods
                        .get(&(short.to_string(), name.to_string()))
                });
            if let Some(sig) = hit {
                return self.call_sig(sig, name, args, &arg_tys, e.span);
            }
        }
        TyRef::new(Ty::Dynamic)
    }

    /// `Point { x: 1 }` / `Msg::Move { .. }`：字段逐个对类型。
    fn expr_struct_lit(&mut self, e: &Expr) -> TyRef {
        let ExprKind::StructLit { path, fields } = &e.kind else {
            unreachable!("expr_struct_lit only handles StructLit")
        };
        // `Msg::Move { x: 1 }`：enum 的结构变体。
        //
        // 必须先于"把路径当类型名"那一步：`qualify("Msg::Move")` 会
        // 得到一个不存在的类型名，`struct_field_tys` 查不到，于是静默
        // 放行成 `Ty::Named("Msg::Move")` —— 那个类型的值永远造不出来。
        if let Some((en, v)) = variant_ref(path) {
            let hit = self
                .owner
                .enum_variant(&en, v)
                .map(|(f, v)| (f, v.name, v.shape));
            if let Some((en_full, vname, shape)) = hit {
                if let VariantShape::Struct(fs) = &shape {
                    for f in fields {
                        let v = self.expr(&f.value);
                        match fs.iter().find(|(n, _)| n == &f.name) {
                            Some((_, want)) => {
                                let want = TyRef::resolve(want, self.owner.aliases);
                                let v = self.adopt_empty_literal(&v, &f.value, &want);
                                self.check_value(&v, &want, f.value.span, "field");
                            }
                            None => self.owner.error(
                                format!("enum variant `{en}::{vname}` has no field `{}`", f.name),
                                f.span,
                            ),
                        }
                    }
                    let missing: Vec<String> = fs
                        .iter()
                        .map(|(n, _)| n.clone())
                        .filter(|n| !fields.iter().any(|f| &f.name == n))
                        .collect();
                    if !missing.is_empty() {
                        self.owner.error(
                            format!(
                                "enum variant `{en}::{vname}` is missing field {}",
                                missing.join(", ")
                            ),
                            e.span,
                        );
                    }
                } else {
                    self.owner.error(
                        format!(
                            "enum variant `{en}::{vname}` is not a struct variant: construct it with `(...)`"
                        ),
                        e.span,
                    );
                }
                return TyRef::new(Ty::Named(en_full));
            }
        }
        // 限定名：`mod a` 里写 `Point` 要能落到 `a::Point`（ADR-023）
        let name = self.owner.qualify(&path.segments.join("::"));
        let shown = last_seg(&name).to_string();
        if let Some(decl) = self.owner.struct_field_tys(&name) {
            for f in fields {
                let v = self.expr(&f.value);
                match decl.iter().find(|(n, _)| n == &f.name) {
                    Some((_, want)) => {
                        let v = self.adopt_empty_literal(&v, &f.value, want);
                        self.check_value(&v, want, f.value.span, "field");
                    }
                    None => self.owner.error(
                        format!("struct `{shown}` has no field `{}`", f.name),
                        f.span,
                    ),
                }
            }
        } else if self.owner.is_handle(&shown) {
            // 句柄带构造器：`Counter { n: 5 }` 是一次宿主工厂调用。
            //
            // 这里的名字是**参数名**，不是字段名 —— 句柄没有字段，对象在宿主
            // 那边。按构造器签名核，拼错 / 缺参当场报。
            let ctor = self
                .owner
                .external
                .handle_ctor(&name)
                .or_else(|| self.owner.external.handle_ctor(&shown))
                .cloned();
            match ctor {
                Some(ctor) => {
                    for f in fields {
                        if !ctor.params.iter().any(|p| *p == f.name) {
                            self.owner.error(
                                format!(
                                    "`{shown}` constructor has no parameter `{}` (it takes: {})",
                                    f.name,
                                    ctor.params.join(", ")
                                ),
                                f.span,
                            );
                        }
                        self.expr(&f.value);
                    }
                    let missing: Vec<&str> = ctor
                        .params
                        .iter()
                        .map(String::as_str)
                        .filter(|p| !fields.iter().any(|f| f.name == *p))
                        .collect();
                    if !missing.is_empty() {
                        self.owner.error(
                            format!(
                                "`{shown}` is missing constructor parameter(s): {}",
                                missing.join(", ")
                            ),
                            e.span,
                        );
                    }
                }
                None => {
                    // 没有构造器的句柄：对象在 Rust 那边，脚本手里只有一个引用 ——
                    // 字面量构造出来的是个"没有实体"的空壳，不能放行。
                    self.owner.error(
                        format!(
                            "`{shown}` is a host handle and cannot be built from script code: it is backed by a host object, so reach it through a host-provided function (the one returning `{shown}`, for example)"
                        ),
                        e.span,
                    );
                    for f in fields {
                        self.expr(&f.value);
                    }
                }
            }
        } else {
            for f in fields {
                self.expr(&f.value);
            }
        }
        TyRef::new(Ty::Named(name))
    }

    /// `match` 表达式：所有分支类型的公共上界。
    fn expr_match(&mut self, e: &Expr) -> TyRef {
        let ExprKind::Match { scrutinee, arms } = &e.kind else {
            unreachable!("expr_match only handles Match")
        };
        let s = self.expr(scrutinee);
        // 必须穷尽。漏一个分支是真正的 bug，静默退回 `None` 会把
        // 报错点推到几行之外别处（那里只会说"拿到的不是 int"）。
        // `Point { .. }` / `Point { x, y }` 这种不带常量的解构也算覆盖。
        let covered = arms
            .iter()
            .any(|a| a.guard.is_none() && is_catch_all(&a.pattern));
        if !covered {
            // enum 的变体集合是编译期封闭的：把变体列全就不用写 `_`。
            // 但 `Msg?` 不行 —— 它可能是 `None`，那是变体表之外的另一个值；
            // `any` 更不行，静态根本不知道里头是什么。
            let target = match (&s.ty, s.nullable) {
                (Ty::Named(n), false) => self.owner.enum_info(n).map(|e| {
                    let vs: Vec<(String, u32)> =
                        e.variants.iter().map(|v| (v.name.clone(), v.tag)).collect();
                    (n.clone(), vs)
                }),
                // `Result<T>` 的运行期就是那个 enum：变体集合照旧是 `Ok`/`Err`，
                // 载荷参数不影响穷尽性。
                (Ty::ResultOf(..), false) => self.owner.enum_info("Result").map(|e| {
                    let vs: Vec<(String, u32)> =
                        e.variants.iter().map(|v| (v.name.clone(), v.tag)).collect();
                    ("Result".to_string(), vs)
                }),
                _ => None,
            };
            match target {
                Some((enum_name, vs)) => {
                    self.check_enum_exhaustive(arms, &enum_name, &vs, scrutinee.span)
                }
                None => {
                    let at = arms.last().map(|a| a.span).unwrap_or(scrutinee.span);
                    self.owner.error(
                        "`match` is not exhaustive: add a `_ => ...` or `v => ...` arm to cover the rest"
                            .to_string(),
                        at,
                    );
                }
            }
        }
        // 分支合并：`(类型, 有没有哪支给了 None)`。
        //
        // 带上"可空"这一位，是因为 `match q { None => None, … => v }`
        // 结果本来就该是 `T?`。以前这里只合并 `Ty`，两种情况都错：
        // `None` 与具体类型被判成"分支类型不一致"，而 `T?` 与 `T`
        // 又丢掉可空性（结果变成非空，等于替脚本担保了它没担保的事）。
        let mut out: Option<(Ty, bool)> = None;
        // 可空收窄（与 `if x != None` 同一条思路，ADR-030）：
        // `match x { None => …, v => … }` 里，走到 `v` 那支时 `x`
        // 一定**不是** None。以前 `v` 仍按 `T?` 绑，于是
        // `v => Ok(v)` 报"载荷类型可能为 None"、`v as string` 成了唯一出路。
        //
        // 只在 `None` 臂**之后**才收窄：`match x { v => …, None => … }`
        // 的第一个 `v` 拿到的可能还是 None，收窄就是撒谎。
        let mut past_none = false;
        for arm in arms {
            let mut arm_ty = s.clone();
            let arm_is_none = arm.guard.is_none()
                && matches!(
                    arm.pattern.kind,
                    PatternKind::Lit(rua_syntax::lexer::Lit::None)
                );
            if past_none && s.nullable && !arm_is_none {
                arm_ty.nullable = false;
            }
            self.push();
            self.pattern(&arm.pattern, &arm_ty, Some(scrutinee));
            let t = self.expr(&arm.body);
            self.pop();
            if arm_is_none {
                past_none = true;
            }
            out = Some(match out {
                None => (t.ty.clone(), t.nullable || t.ty == Ty::None),
                Some((prev, null)) => {
                    let null = null || t.nullable || t.ty == Ty::None;
                    if t.ty == Ty::Never {
                        // 这一支不落空（`return` / `break` / `panic`），
                        // 不参与合并 —— 否则整个 `match` 会被推成 never。
                        (prev, null)
                    } else if prev == Ty::Never {
                        (t.ty, null)
                    } else if prev == Ty::None || t.ty == Ty::None {
                        // `None` 臂和别的分支合并 = 那个类型 + 可空
                        let other = if prev == Ty::None { t.ty.clone() } else { prev };
                        (other, true)
                    } else if prev.compatible(&t.ty) {
                        if prev.is_dynamic() {
                            (prev, null)
                        } else {
                            (t.ty, null)
                        }
                    } else {
                        self.owner.error(
                            format!(
                                "`match` arms have different types: {} / {}",
                                prev.display(),
                                t.ty.display()
                            ),
                            arm.span,
                        );
                        (Ty::Dynamic, null)
                    }
                }
            });
        }
        let (ty, nullable) = out.unwrap_or((Ty::None, false));
        let mut r = TyRef::new(ty);
        r.nullable = nullable;
        r
    }

    fn expr(&mut self, e: &Expr) -> TyRef {
        match &e.kind {
            ExprKind::Int(_) => TyRef::new(Ty::Int),
            ExprKind::Float(_) => TyRef::new(Ty::Float),
            ExprKind::Str(_) => TyRef::new(Ty::Str),
            ExprKind::Interp(pieces) => {
                // 插值里的子表达式也要走一遍类型推导：常量引用需要靠这里
                // 把解析结果记进 span 表，编译器才能内联成字面量。
                for piece in pieces {
                    if let rua_syntax::ast::StrPiece::Expr(x) = piece {
                        let _ = self.expr(x);
                    }
                }
                TyRef::new(Ty::Str)
            }
            ExprKind::Lit(lit) => match lit {
                rua_syntax::lexer::Lit::Bool(_) => TyRef::new(Ty::Bool),
                rua_syntax::lexer::Lit::None => TyRef::new(Ty::None),
            },

            // `await expr`（ADR-067）：操作数必须是 `Future<T>`，结果是 `T`。
            // `any` 原样透传（半强类型：没标注就不管）。B1 时这里返回 `any`，
            // 现在 `Ty::Future` 有了，就能把"await 一个非 Future"拦在编译期。
            ExprKind::Await(inner) => {
                // 位置检查先做：即便类型这块也错了，也不该只报类型不报位置。
                if !self.owner.in_async {
                    self.owner.error(
                        "`await` is only allowed inside `async fn`: make the enclosing function `async fn`"
                            .to_string(),
                        e.span,
                    );
                }
                let t = self.expr(inner);
                match t.ty {
                    Ty::Future(inner_ty) => TyRef::new(*inner_ty),
                    Ty::Dynamic => TyRef::new(Ty::Dynamic),
                    other => {
                        self.owner.error(
                            format!(
                                "`await` only works on a Future: this is inferred as {}, and only calling an `async fn` produces a Future",
                                other.display()
                            ),
                            e.span,
                        );
                        TyRef::new(Ty::Dynamic)
                    }
                }
            }

            // 名字：先局部变量，再顶层函数（函数值），否则动态（可能是导入项）
            ExprKind::Path(p) => {
                if p.segments.len() == 1 {
                    let name = p.last();
                    let local = self.lookup(name);
                    // 只有"真动态"才继续往下猜；具名类型带出去（它同样不参与强检查，
                    // 只用来回答 trait 约束与给 JIT 标注）
                    if local.ty != Ty::Dynamic {
                        return local;
                    }
                    if let Some(sig) = self.owner.symbols.function(name) {
                        // 函数值带上声明里的形状：`let f = add;` 之后
                        // `f: function(int, int) -> int` 才比得动（ADR-020）
                        let ft = FnTy::from_sig(sig, self.owner.aliases);
                        return TyRef::new(Ty::Func(Some(Box::new(ft))));
                    }
                }
                // 编译期常量：静态类型取声明类型，值记录到类型表的 span 侧表，
                // 供 emit 阶段直接内联，不需要再做一次名字解析。
                if let Some(info) = self.owner.const_for_path(p) {
                    if let Some(value) = info.value.clone() {
                        self.owner.table.record_const(e.span, value);
                        return info.ty;
                    }
                    // 常量本身已在声明处报错：这里不级联，按动态放行。
                    return TyRef::new(Ty::Dynamic);
                }
                // `Suit::Hearts`：enum 变体的构造，静态类型就是那个 enum 本身。
                //
                // 这一段只改**静态类型**，不改运行期表示 —— 值仍然是对象，
                // 由 emit 拼成 `Object { desc: Suit, $tag: k }`。
                // 多段路径还可能是 `mod::fn`（函数值），那两种都不是，落到下面
                // 退回 `Dynamic`，让 emit 按原来的"未知名字"报错。
                if let Some((en, var)) = variant_path(p) {
                    if let Some((full, _)) = self.owner.enum_variant(&en, var) {
                        return TyRef::new(Ty::Named(full.to_string()));
                    }
                }
                TyRef::new(Ty::Dynamic)
            }
            // `self` 在 AST 里是独立节点，不走 `Path`：从作用域取，
            // `impl X { fn m(self) }` 里它的类型就是 `X`（见 `Infer::function`）
            ExprKind::SelfValue => self.lookup("self"),

            // `e?`：**`?` 只管"没有值"**，`Result` 是普通类型，不参与（ADR-029）。
            // 静态类型就是内层去掉可空 —— `Player?` 之后是 `Player`。
            ExprKind::Try(inner) => {
                let mut t = self.expr(inner);
                t.nullable = false;
                t
            }

            // `e as T`：这是**类型断言的出口**，静态类型直接就是 `T`。
            //
            // 关键点：它把 `Dynamic` 一脚踢开。`let x: any = ...; x as int` 之后
            // `x as int` 的类型是 `int`，后续运算能用整数快路径 —— 这就是
            // "纯度在边界检查一次、后面继续快"的实现位置（ADR-012）。
            //
            // 内层不求值类型也不报错：`any` 本来就什么都能断言成什么，
            // 运行期才验。但目标类型的名字如果是拼错的，交给 emit 报。
            // `x as T` 的结果静态类型就是 `T`。但"静态已能判死"的断言不该
            // 留到运行期 —— 那是必然 panic，写的人多半是写错了目标类型。
            ExprKind::Cast { expr, ty } => {
                let want = self.resolve_ref(ty);
                let got = self.expr(expr);
                self.cast_check(&got, &want, e.span);
                want
            }

            // `x has Trait`：结果是 bool，trait 名编译期校验。
            //
            // 它是断言，写错名字不该等到运行期才 panic —— `reflect.implements`
            // 收字符串可以拼错（查询），`has` 不行（ADR-018）。
            ExprKind::Has { expr, trait_name } => {
                let _ = self.expr(expr);
                // 按末段判 —— 和 `impl` / `as` 的短名规则一致：`a::Shape`
                // 与 `Shape` 是同一份声明。
                //
                // 除了"声明可见"，本模块里**写过 `impl`** 也算已知：`use a;`
                // 只绑定模块名，`a` 的 trait 不会进 `known`，但 `impl a::Shape
                // for a::Sq` 明明就在这个文件里，拿它当未定义是假报。
                let short = trait_name.rsplit("::").next().unwrap_or(trait_name);
                let implemented = self.owner.impls.iter().any(|(t, _)| {
                    t.as_deref()
                        .is_some_and(|t| t.rsplit("::").next() == Some(short))
                });
                // 写了全路径（`a::Shape`）就不在本模块判存在性 —— `use a;`
                // 只绑模块名，`a` 的 trait 不进 `known`，在这里判会全是假报。
                // 单段名必须查得到，那才是"拼错"最可能的样子。
                if !trait_name.contains("::")
                    && !self.owner.is_known_trait(short)
                    && !implemented
                {
                    self.owner
                        .error(format!("undefined trait `{trait_name}`"), e.span);
                }
                // 和 `as` 同构：断言通过后交出的**是原值**（运行期不变）。
                // 静态上收窄成 trait：`p has Shape` 之后能直接调 `p.area()`，
                // 返回类型按 trait 声明取 —— 否则整条链又是 `any`，
                // 而且"断言通过了却什么都不能调"没有意义。
                TyRef::new(Ty::Named(short.to_string()))
            }

            ExprKind::Unary { op, rhs } => {
                let t = self.expr(rhs);
                match op {
                    rua_syntax::ast::UnOp::Neg => {
                        if !t.ty.is_numeric() && !t.ty.is_dynamic() {
                            self.owner.error(
                                format!("unary `-` cannot be applied to {}", t.ty.display()),
                                e.span,
                            );
                            return TyRef::new(Ty::Dynamic);
                        }
                        TyRef::new(t.ty)
                    }
                    rua_syntax::ast::UnOp::Not => {
                        self.expect_bool(&t, rhs.span, "operand of `!`");
                        TyRef::new(Ty::Bool)
                    }
                }
            }

            ExprKind::Binary { .. } => self.expr_binary(e),

            ExprKind::Assign { target, value, .. } => {
                let v = self.expr(value);
                // 赋值是"契约 vs 暂定"的分水岭（ADR-030）：
                // 标注过的变量按标注验（`let x: string` 收到 `int` 就报）；
                // 未标注的只把类型放宽 —— 脚本里 `let x = "s"; x = 1` 不该断。
                if let ExprKind::Path(p) = &target.kind {
                    let name = p.last();
                    if self.is_annotated(name) {
                        let declared = self.lookup(name);
                        let v = self.adopt_empty_literal(&v, value, &declared);
                        self.check_value(&v, &declared, value.span, "assignment");
                    } else {
                        self.widen_local(name, &v);
                    }
                }
                TyRef::new(Ty::None)
            }

            ExprKind::Range { .. } => TyRef::new(Ty::Dynamic),

            ExprKind::Field { obj, name, .. } => {
                let t = self.expr(obj);
                let ty = self.owner.field_type(&t.ty, name, e.span);
                TyRef::new(ty)
            }

            ExprKind::Index { obj, index } => {
                let o = self.expr(obj);
                let i = self.expr(index);
                // 下标类型看**容器**：数组 / 字符串要 int，字典接受
                // `None | bool | int | string`（§5.4）。容器类型未知时，
                // int 和 string 都合法（可能是个 array，也可能是个 dict），
                // 只拦明确不可能的 —— 半强类型：类型链一断就不拦。
                let bad_index = match &o.ty {
                    Ty::Dict => {
                        !matches!(i.ty, Ty::None | Ty::Bool | Ty::Int | Ty::Str)
                            && !i.ty.is_dynamic()
                    }
                    Ty::DictOf(k, _) => {
                        // 有键类型就按它查：`dict<string, int>` 收 `1` 是错
                        !k.compatible(&i.ty) && !i.ty.is_dynamic()
                    }
                    Ty::Array | Ty::Str | Ty::ArrayOf(_) | Ty::ColumnOf(_) => {
                        !matches!(i.ty, Ty::Int) && !i.ty.is_dynamic()
                    }
                    _ => {
                        !matches!(i.ty, Ty::Int | Ty::Str | Ty::None | Ty::Bool)
                            && !i.ty.is_dynamic()
                    }
                };
                if bad_index {
                    let want = match &o.ty {
                        Ty::Dict => "None / bool / int / string".to_string(),
                        Ty::DictOf(k, _) => k.display(),
                        _ => "int".to_string(),
                    };
                    self.owner.error(
                        format!("index must be {want}, found {}", i.ty.display()),
                        index.span,
                    );
                }
                // 容器有实参就把元素类型带出来 —— 这是 ADR-013 的全部收益：
                // `a[i]` 静态是 `int`，后面的 `s += a[i]` 能用整数路径。
                match o.ty {
                    Ty::ArrayOf(t) => TyRef::new(*t),
                    // `c[i]` 静态是 `P`：读一行拿到的是这个 struct 的一份拷贝
                    // （ADR-090 §语义），静态面上和 `array<P>[i]` 一模一样。
                    Ty::ColumnOf(t) => TyRef::new(*t),
                    Ty::DictOf(_, v) => TyRef::new(*v),
                    Ty::Str => TyRef::new(Ty::Str),
                    // 没实参的 `array` / `dict`：元素类型依然未知
                    _ => TyRef::new(Ty::Dynamic),
                }
            }

            ExprKind::Call { callee, args } => self.expr_call(callee, args, e.span),

            ExprKind::MethodCall { .. } => self.expr_method_call(e),

            ExprKind::StructLit { .. } => self.expr_struct_lit(e),

            ExprKind::Array(items) => {
                // 字面量按元素推类型：`[3, 1]` 就是 `array<int>`，下标出来是 int。
                // 元素类型不一致就退回裸 `array`（混合数组合法，不报错）。
                let mut elem: Option<Ty> = None;
                for i in items {
                    elem = common_ty(elem, self.expr(i).ty);
                }
                match elem {
                    None | Some(Ty::Dynamic) => TyRef::new(Ty::Array),
                    Some(t) => TyRef::new(Ty::ArrayOf(Box::new(t))),
                }
            }

            ExprKind::Block(b) => self.block(b),

            ExprKind::If { cond, then, else_ } => {
                let c = self.expr(cond);
                self.expect_bool(&c, cond.span, "`if` condition");
                let t = self.block(then);
                let ety = match else_ {
                    Some(e) => self.expr(e),
                    None => TyRef::new(Ty::None),
                };
                // `never` 分支不参与值的合流：`if c { return 1; } else { 2 }`
                // 的结果类型是 `int`，不是 `never`；两边都 never 才是 never。
                if t.ty == Ty::Never && ety.ty == Ty::Never {
                    return TyRef::new(Ty::Never);
                }
                if t.ty == Ty::Never {
                    return ety;
                }
                if ety.ty == Ty::Never {
                    return t;
                }
                // 一边是 `None`：合出来是另一边的可空形态 —— `if c { p } else { None }` 是 `Point?`。
                // 两条都 `None` 就还是 `None`。
                if t.ty == Ty::None || ety.ty == Ty::None {
                    return if t.ty == Ty::None && ety.ty == Ty::None {
                        TyRef::new(Ty::None)
                    } else if t.ty == Ty::None {
                        TyRef { ty: ety.ty, nullable: true }
                    } else {
                        TyRef { ty: t.ty, nullable: true }
                    };
                }
                if !t.ty.compatible(&ety.ty) {
                    self.owner.error(
                        format!(
                            "`if` branches have different types: {} / {}",
                            t.ty.display(),
                            ety.ty.display()
                        ),
                        e.span,
                    );
                    return TyRef::new(Ty::Dynamic);
                }
                if t.is_dynamic() || ety.is_dynamic() {
                    return TyRef::new(Ty::Dynamic);
                }
                TyRef::new(t.ty)
            }

            ExprKind::Match { .. } => self.expr_match(e),

            ExprKind::While { cond, body } => {
                let c = self.expr(cond);
                self.expect_bool(&c, cond.span, "`while` condition");
                self.block(body);
                TyRef::new(Ty::None)
            }

            ExprKind::Loop { body } => {
                self.block(body);
                TyRef::new(Ty::None)
            }

            ExprKind::For { bind, iter, body } => {
                let it = self.expr(iter);
                // 循环变量按容器的元素类型走：`for v in array<int>` 的 `v` 是
                // `int`。裸 `array` 仍是 Dynamic。dict 遍历 v1 不支持（运行期
                // 报"`len` 需要 array"），这里不给类型，免得静态显得比实际更强。
                let bind_ty = match &it.ty {
                    Ty::ArrayOf(e) => TyRef::new(e.as_ref().clone()),
                    // `for i in 0..n`：区间只装下标，元素类型就是 `int`。
                    // 以前这里退成 `any`，于是 `t = t + i` 把 `t` 也拖成 `any`，
                    // 报错点跑到函数返回处（"函数返回值类型未知"），离真正的
                    // 源头十几行远 —— 纯粹是静态信息缺了一块，不是功能缺。
                    Ty::Dynamic if matches!(iter.kind, ExprKind::Range { .. }) => {
                        TyRef::new(Ty::Int)
                    }
                    // 迭代器协议（ADR-027）：`fn next(self) -> T?`，`None` 表示结束。
                    // 循环变量是 `T`（去掉可空）—— 进到循环体时一定不是 None。
                    Ty::Named(n) => match self.owner.method_sig(n, "next") {
                        Some(sig) => match &sig.ret {
                            Some(r) if r.nullable => {
                                let mut t = TyRef::resolve(r, self.owner.aliases);
                                t.nullable = false;
                                t
                            }
                            Some(r) => {
                                self.owner.diags.push(
                                    Diagnostic::error(
                                        format!(
                                            "`{n}::next` returns `{}`, so `for` cannot tell when to stop",
                                            TyRef::resolve(r, self.owner.aliases).ty.display()
                                        ),
                                        e.span,
                                    )
                                    .with_note(
                                        "an iterator's `next` must return `T?`: use `None` to mean there is no next item",
                                    ),
                                );
                                TyRef::new(Ty::Dynamic)
                            }
                            None => TyRef::new(Ty::Dynamic),
                        },
                        None => TyRef::new(Ty::Dynamic),
                    },
                    _ => TyRef::new(Ty::Dynamic),
                };
                self.push();
                self.define(bind.clone(), bind_ty, false, e.span);
                self.block(body);
                self.pop();
                TyRef::new(Ty::None)
            }

            ExprKind::Return(v) => {
                let ty = match v {
                    Some(v) => self.expr(v),
                    None => TyRef::new(Ty::None),
                };
                let want = self.ret.clone();
                let ty = match v {
                    Some(v) => self.adopt_empty_literal(&ty, v, &want),
                    None => ty,
                };
                self.return_tys.push(ty.clone());
                self.check_value(&ty, &want, e.span, "return value");
                // `return` 的值类型是 **never**，不是 `None`。
                //
                // 以前这里是 `Ty::None`，于是 `match` 里"某分支 `return`"被当成
                // 一个 `None` 值参与分支合并 —— 与另一分支的 `int` 不兼容，
                // 报"`match` 分支类型不一致：None / int"。而"提前 return 错误"
                // 正是 `Result` 风格的惯用写法，这条误报把人逼回 `if` + `as`。
                // `Ty::Never` 与任何类型兼容（`compatible` 里已放行），分支合并
                // 也早就认得它（见 `Match` 的 `prev == Ty::Never` 那一支）。
                TyRef::new(Ty::Never)
            }
            ExprKind::Break(v) => {
                // 循环**不产生值**：`break v` 里的 `v` 会被求值，然后被丢掉。
                //
                // 以前这里给 `v` 推类型、整个 `break` 记成 `None`，于是
                // `let r = loop { break 5 }` 检查全过（静态说 `r` 是 `int`）、
                // 运行期 `r` 是 `None`，撞"标注是 int，实际是 None"——静默错，
                // 比误报严重。语言里没有带值跳出，就别让它看起来有。
                if let Some(v) = v {
                    self.expr(v);
                    self.owner.error(
                        "a loop cannot produce a value: `break` takes no value (`for` / `while` / `loop` only break out)"
                            .to_string(),
                        v.span,
                    );
                }
                // 跳出之后这一句不再往下走，值是 `never` —— 这样
                // `match x { 1 => break, _ => 5 }` 不会被判成"分支类型不一致"。
                TyRef::new(Ty::Never)
            }
            ExprKind::Continue => TyRef::new(Ty::None),

            // 字典：键与值同样按字面量推类型（`#{ "a": 1 }` → `dict<string, int>`）。
            // "键必须是可哈希类型"仍不做静态检查，交给运行期报清晰错误。
            ExprKind::Dict(pairs) => {
                let mut key: Option<Ty> = None;
                let mut val: Option<Ty> = None;
                for (k, v) in pairs {
                    key = common_ty(key, self.expr(k).ty);
                    val = common_ty(val, self.expr(v).ty);
                }
                match (key, val) {
                    (Some(k), Some(v)) if k != Ty::Dynamic && v != Ty::Dynamic => {
                        TyRef::new(Ty::DictOf(Box::new(k), Box::new(v)))
                    }
                    _ => TyRef::new(Ty::Dict),
                }
            }

            ExprKind::Closure { params, ret, body } => {
                // 匿名函数自成作用域，返回类型按函数体推（推不出才是动态）。
                // `return` 必须按**闭包自己的**返回契约检查，而不是沿用外层
                // 函数的返回类型 —— 否则 `fn main() -> int { let f = |x| -> None {
                // return; }; }` 会把 `return;` 错报成 main 的 int 返回不匹配。
                self.push();
                for p in params {
                    let ty = self.resolve_opt(&p.ty);
                    self.define(p.name.clone(), ty, p.ty.is_some(), p.span);
                }
                let annotated = ret
                    .as_ref()
                    .map(|t| self.resolve_opt(&Some(t.clone())));
                let closure_ret = annotated
                    .clone()
                    .unwrap_or_else(|| TyRef::new(Ty::Dynamic));
                let saved_ret = std::mem::replace(&mut self.ret, closure_ret);
                let saved_returns = std::mem::take(&mut self.return_tys);
                let body_ty = self.expr(body);
                let return_tys = std::mem::replace(&mut self.return_tys, saved_returns);
                self.ret = saved_ret;
                self.pop();
                // 写了 `-> T` 就以标注为准：这正是"推不出来"时唯一能钉住的地方
                let ret_ty = match annotated {
                    Some(want) => {
                        // 标注和函数体都具体、又对不上，就是**说错了** —— 当场报，
                        // 别等到调用方拿到一个和签名不符的值。
                        if !want.is_dynamic()
                            && !body_ty.ty.is_dynamic()
                            && !want.ty.compatible(&body_ty.ty)
                        {
                            self.owner.error(
                                format!(
                                    "the closure is annotated to return `{}`, but its body is inferred as `{}`",
                                    want.ty.display(),
                                    body_ty.ty.display()
                                ),
                                body.span,
                            );
                        }
                        want.ty
                    }
                    None => {
                        // 未标注：合并尾表达式与所有 `return` 的值类型。
                        // 只有 `return` 的闭包（末尾是 `return x;`）不能把整体
                        // 推成 `Never` / `None`，否则函数类型会丢返回值类型。
                        let mut acc: Option<TyRef> = if body_ty.ty == Ty::Never {
                            None
                        } else {
                            Some(body_ty.clone())
                        };
                        for ty in return_tys {
                            acc = Some(match acc {
                                Some(prev) => join_ty(&prev, &ty),
                                None => ty,
                            });
                        }
                        acc.map(|t| t.ty).unwrap_or(Ty::None)
                    }
                };
                // 形状能给出参数，返回类型取标注或函数体的推导结果
                let ft = FnTy {
                    is_async: false,
                    params: params
                        .iter()
                        .map(|p| self.resolve_opt(&p.ty).ty)
                        .collect(),
                    ret: Box::new(ret_ty),
                };
                TyRef::new(Ty::Func(Some(Box::new(ft))))
            }
        }
    }

    /// enum 的穷尽检查（ADR-028 第 4 步）。
    ///
    /// `variants` 是 `(名字, tag)` 摘要，先拷出来再判 —— 后面要 `&mut self.owner`
    /// 报错，不能同时挂着 `&EnumInfo`。
    ///
    /// 三条规矩：
    ///
    /// * 无 guard 的 `_` / `v` 直接算全覆盖；
    /// * 变体模式只在其载荷全是"什么都收"时才算覆盖整个变体 ——
    ///   `Move(0, b)` 只盖住一部分值，既不构成覆盖，也不算重复；
    /// * 同一个变体被两个分支完整覆盖才是"不会命中"（保守：宁可少报）。
    fn check_enum_exhaustive(
        &mut self,
        arms: &[MatchArm],
        enum_name: &str,
        variants: &[(String, u32)],
        scrutinee_span: Span,
    ) {
        let short = short_name(enum_name).to_string();
        let mut hit: Vec<u32> = Vec::new();
        for arm in arms {
            // 带 guard 的分支不保证覆盖，跳过
            if arm.guard.is_some() {
                continue;
            }
            match enum_coverage(&arm.pattern, variants) {
                Coverage::All => return,
                Coverage::Partial(tags) => {
                    for t in tags {
                        if hit.contains(&t) {
                            let name = variants
                                .iter()
                                .find(|(_, x)| *x == t)
                                .map(|(n, _)| n.as_str())
                                .unwrap_or("?");
                            self.owner.error(
                                format!(
                                    "variant `{short}::{name}` is already covered exhaustively above, so this arm can never match"
                                ),
                                arm.span,
                            );
                        } else {
                            hit.push(t);
                        }
                    }
                }
            }
        }
        let missing: Vec<&str> = variants
            .iter()
            .filter(|(_, t)| !hit.contains(t))
            .map(|(n, _)| n.as_str())
            .collect();
        if !missing.is_empty() {
            let at = arms.last().map(|a| a.span).unwrap_or(scrutinee_span);
            self.owner.error(
                format!(
                    "`match` is not exhaustive: enum `{short}` still has variant(s) `{}` without an arm (add them, or add a `_ => ...` arm)",
                    missing.join("`、`")
                ),
                at,
            );
        }
    }

    fn pattern(
        &mut self,
        p: &rua_syntax::ast::Pattern,
        scrutinee: &TyRef,
        src: Option<&Expr>,
    ) {
        match &p.kind {
            PatternKind::Binding(name) => {
                self.define(name.clone(), scrutinee.clone(), false, p.span);
            }
            PatternKind::Int(_) => {}
            PatternKind::Float(_) => {}
            PatternKind::Str(_) => {}
            PatternKind::Lit(_) => {}
            PatternKind::Wild => {}
            // 大写名字在 parser 里是 `Path`：分析层才知道它是 struct、enum
            // 变体，还是"什么都没有"
            PatternKind::Path(path) => {
                let name = path.segments.join("::");
                // `Msg::Quit`：enum 单元变体。它匹配的是**值**，不是类型，
                // 所以不能走下面"类型模式"那条路（那条会用 `IsType` 比类型）。
                if let Some((en, var)) = variant_ref(path) {
                    let hit = self
                        .owner
                        .enum_variant(&en, var)
                        .map(|(f, v)| (f, v.shape));
                    if let Some((en_full, shape)) = hit {
                        if shape != VariantShape::Unit {
                            self.owner.error(
                                format!(
                                    "variant `{name}` carries a payload: write `{name}(...)` or `{name} {{ ... }}`"
                                ),
                                p.span,
                            );
                        }
                        self.narrow(&TyRef::new(Ty::Named(en_full)), src, p.span);
                        return;
                    }
                }
                if let Some(info) = self.owner.const_for_path(path) {
                    if let Some(value) = info.value.clone() {
                        self.owner.table.record_const(p.span, value);
                        return;
                    }
                }
                if self.owner.known.is_struct(&name) {
                    self.narrow(&TyRef::new(Ty::Named(name)), src, p.span);
                } else if self.owner.known.is_handle(&name) {
                    // 句柄当类型模式：`Value::Host` 槽里记着宿主声明的类型名，
                    // `IsType` 按名字回查 descriptor 判得出来。分支内同样收窄。
                    self.narrow(&TyRef::new(Ty::Named(name)), src, p.span);
                } else if self.owner.is_known_trait(&name) {
                    self.owner.diags.push(
                        Diagnostic::error(
                            format!("trait `{name}` as a pattern must be written `dyn {name}`"),
                            p.span,
                        )
                        .with_note("`dyn Shape` matches anything implementing Shape; write the concrete type `Sq` directly"),
                    );
                } else {
                    // enum 名对了、变体名拼错：报得具体一点
                    let have = variant_path(path).and_then(|(en, _)| {
                        self.owner.enum_info(&en).map(|info| {
                            info.variants
                                .iter()
                                .map(|v| v.name.clone())
                                .collect::<Vec<String>>()
                        })
                    });
                    let names = variant_path(path).unwrap_or_default();
                    match have {
                        Some(have) => self.owner.error(
                            format!(
                                "enum `{}` has no variant `{}` (it has: {})",
                                names.0,
                                names.1,
                                have.join(", ")
                            ),
                            p.span,
                        ),
                        None => self.owner.error(
                            format!(
                                "`{name}` cannot be a pattern (write the type `{name}` directly, `dyn Trait` for a capability, `Enum::Variant` for a variant)"
                            ),
                            p.span,
                        ),
                    }
                }
            }
            // `Msg::Move(a, b)`：enum 元组变体解构。
            //
            // 载荷按位置绑：第 i 个模式的类型就是 `Tuple[i]`。个数不符要报 ——
            // 少绑一个会让后面的载荷静默变成"读不到"。
            PatternKind::Variant { path, items } => {
                let q = path.segments.join("::");
                let hit = variant_ref(path).and_then(|(en, v)| {
                    self.owner
                        .enum_variant(&en, v)
                        .map(|(f, v)| (f, v.name, v.shape))
                });
                let Some((en_full, vname, shape)) = hit else {
                    self.owner.error(
                        format!("`{q}` is not an enum variant (write `Enum::Variant(...)`)"),
                        p.span,
                    );
                    for i in items {
                        self.pattern(i, &TyRef::new(Ty::Dynamic), None);
                    }
                    return;
                };
                let tys = match &shape {
                    VariantShape::Tuple(tys) => tys.clone(),
                    _ => {
                        self.owner.error(
                            format!("variant `{vname}` is not a tuple variant: destructure with `{vname} {{ ... }}`"),
                            p.span,
                        );
                        Vec::new()
                    }
                };
                if !tys.is_empty() && tys.len() != items.len() {
                    self.owner.error(
                        format!(
                            "variant `{vname}` has {} payload(s), but the pattern binds {}",
                            tys.len(),
                            items.len()
                        ),
                        p.span,
                    );
                }
                // `Result<T, E>` 的载荷按参数绑，不用 `as`：
                // `Ok(v)` 是 `T`，`Err(e)` 是 `E`。
                let payload = match (&scrutinee.ty, vname.as_str()) {
                    (Ty::ResultOf(t, _), "Ok") => Some(t.as_ref().clone()),
                    (Ty::ResultOf(_, e), "Err") => Some(e.as_ref().clone()),
                    _ => None,
                };
                for (i, sub) in items.iter().enumerate() {
                    let ty = match (&payload, i) {
                        (Some(t), 0) => TyRef::new(t.clone()),
                        _ => tys
                            .get(i)
                            .map(|t| TyRef::resolve(t, self.owner.aliases))
                            .unwrap_or_else(|| TyRef::new(Ty::Dynamic)),
                    };
                    self.pattern(sub, &ty, None);
                }
                self.narrow(&TyRef::new(Ty::Named(en_full)), src, p.span);
            }

            // 类型模式（ADR-027）：`int` / `Sq` / `dyn Shape`
            PatternKind::Type(r) => {
                let narrowed = TyRef::resolve(r, self.owner.aliases);
                if r.is_dyn {
                    // 静态能给具名类型下结论：`match p { dyn Shape => ... }`
                    self.impl_bound(&r.name, scrutinee, p.span);
                }
                self.narrow(&narrowed, src, p.span);
            }
            // 解构出来的字段按 struct 声明取类型：`match p { P { x, y } => x * 10 + y }`
            // 里 `x` / `y` 就是字段类型。取不到（trait 对象 / 未知类型）才 Dynamic。
            PatternKind::Struct { path, fields, .. } => {
                // `Msg::Point { x, y }`：enum 的结构变体。
                // 字段类型来自变体声明，不是 struct 表 —— 这两张表互不相干。
                if let Some((en, v)) = variant_ref(path) {
                    let hit = self
                        .owner
                        .enum_variant(&en, v)
                        .map(|(f, v)| (f, v.name, v.shape));
                    if let Some((en_full, vname, shape)) = hit {
                        let fs = match &shape {
                            VariantShape::Struct(fs) => fs.clone(),
                            _ => {
                                self.owner.error(
                                    format!(
                                        "variant `{vname}` is not a struct variant: destructure with `{vname}(...)`"
                                    ),
                                    p.span,
                                );
                                Vec::new()
                            }
                        };
                        for f in fields {
                            let ty = fs
                                .iter()
                                .find(|(n, _)| n == &f.name)
                                .map(|(_, t)| TyRef::resolve(t, self.owner.aliases));
                            if ty.is_none() && !fs.is_empty() {
                                self.owner.error(
                                    format!("variant `{vname}` has no field `{}`", f.name),
                                    f.span,
                                );
                            }
                            let ty = ty.unwrap_or_else(|| TyRef::new(Ty::Dynamic));
                            match &f.pat {
                                None => self.define(f.name.clone(), ty, false, f.span),
                                Some(sub) => self.pattern(sub, &ty, None),
                            }
                        }
                        self.narrow(&TyRef::new(Ty::Named(en_full)), src, p.span);
                        return;
                    }
                }
                let decl = match &scrutinee.ty {
                    Ty::Named(n) => self.owner.struct_field_tys(n),
                    _ => None,
                };
                for f in fields {
                    let ty = decl
                        .as_ref()
                        .and_then(|d| d.iter().find(|(n, _)| n == &f.name))
                        .map(|(_, t)| t.clone())
                        .unwrap_or_else(|| TyRef::new(Ty::Dynamic));
                    match &f.pat {
                        None => self.define(f.name.clone(), ty, false, f.span),
                        Some(sub) => self.pattern(sub, &ty, None),
                    }
                }
            }
            PatternKind::Or(alts) => {
                // 或模式里的类型分支不收窄：`int | string` 收窄成哪个都不对
                for a in alts {
                    self.pattern(a, scrutinee, None);
                }
            }
        }
    }

    /// 分支内把简单变量收窄成目标类型（`match v { int => v + 1 }`）。
    ///
    /// 只有 scrutinee 是单段变量时才有意义：`match f() { ... }` 里没有可收窄的名字。
    fn narrow(&mut self, ty: &TyRef, src: Option<&Expr>, span: Span) {
        if let Some(Expr {
            kind: ExprKind::Path(path),
            ..
        }) = src
            && path.segments.len() == 1
        {
            self.define(path.segments[0].clone(), ty.clone(), false, span);
        }
    }

    // ------------------------------------------------------------ 检查

    fn expect_bool(&mut self, t: &TyRef, span: Span, what: &str) {
        if !t.ty.is_dynamic() && t.ty != Ty::Bool {
            self.owner.error(
                format!(
                    "{what} must be bool, found {} (Rua has no truthiness)",
                    t.ty.display()
                ),
                span,
            );
        }
    }

    /// "这个值实现了 trait 吗"（设计文档 §3.6.1）。
    ///
    /// 只在**具名类型**上下结论：`int` / `array` / 动态值静态上无从判断，
    /// 一律放行。不做"A 且 B"式交集约束 —— 那需要类型系统级 bound，Rua 没有
    /// 类型参数，用空复合 trait 表达就够了。
    fn impl_bound(&mut self, trait_name: &str, got: &TyRef, span: Span) {
        // impl 表不全（有依赖没加载成功）时不下结论：宁可漏报，不能假报
        if !self.owner.impls_complete {
            return;
        }
        let Ty::Named(target) = &got.ty else {
            return;
        };
        let tr = last_seg(trait_name);
        let tg = last_seg(target);
        let ok = self
            .owner
            .impls
            .iter()
            .any(|(t, target)| t.as_deref().map(last_seg) == Some(tr) && last_seg(target) == tg);
        if !ok {
            self.owner.diags.push(
                Diagnostic::error(format!("`{tg}` does not implement trait `{tr}`"), span).with_note(
                    format!("an `impl {tr} for {tg}` in any module counts; you can also widen the parameter type"),
                ),
            );
        }
    }

    /// 内建容器方法的静态面。
    ///
    /// `array` / `dict` 没有 descriptor，VM 里按方法名内联实现
    /// （`array_method` / `dict_method`），所以契约只能在编译器这边复述一份。
    /// 元素/键值类型未知（裸 `array` / `dict`）时只查方法名与参数个数。
    fn container_method(
        &mut self,
        name: &str,
        got: &[TyRef],
        args: &[Expr],
        recv: &Expr,
        ty: &Ty,
    ) -> TyRef {
        let at = |i: usize| args.get(i).map(|a| a.span).unwrap_or(recv.span);
        // 列式容器（ADR-090）：只有 `to_array()` 是列独有的，其余方法按
        // **行式数组的同一套规则**查 —— 这不是偷懒：VM 里那些方法就是先
        // `to_array()` 再交给 `array_method`，静态面照抄运行期才不会有第二套说法。
        if let Ty::ColumnOf(elem) = ty {
            // 列**没有** `contains` / `insert` / `remove` / `pop`：那些是"按位置
            // 改行式数组"的动作，列里没有行这个实体（ADR-090 §边界）。
            // 名字先在这里拦，报错才说得出是 `column` —— 直接递归到 array 的话
            // 用户会看到"array has no method"，而手上根本没有数组。
            const COLUMN_METHODS: &[&str] = &[
                "len", "push", "to_array", "map", "filter", "for_each", "update", "sort",
                "sort_by", "flat_map", "reduce",
            ];
            if !COLUMN_METHODS.contains(&name) {
                self.owner.error(
                    format!(
                        "column has no method `{name}` (available: {})",
                        COLUMN_METHODS.join(" / ")
                    ),
                    recv.span,
                );
                return TyRef::new(Ty::Dynamic);
            }
            if name == "to_array" {
                if !got.is_empty() {
                    self.owner.error(
                        format!("`column.to_array` takes 0 argument(s), got {}", got.len()),
                        recv.span,
                    );
                    return TyRef::new(Ty::Dynamic);
                }
                return TyRef::new(Ty::ArrayOf(elem.clone()));
            }
            // `update(f)`：列独有的就地写回（列里没有"改一行"的引用，只能整批写）。
            // 静态面只查"一个实参 + 是函数"，闭包形状由运行期判定（认不出逐行回退）。
            if name == "update" {
                if got.len() != 1 {
                    self.owner.error(
                        format!("`column.update` takes 1 argument(s), got {}", got.len()),
                        recv.span,
                    );
                    return TyRef::new(Ty::Dynamic);
                }
                if let Some(g) = got.first()
                    && !matches!(g.ty, Ty::Func(_))
                    && !g.ty.is_dynamic()
                {
                    self.owner.error(
                        format!("`update` takes a function, found {}", g.ty.display()),
                        at(0),
                    );
                    return TyRef::new(Ty::Dynamic);
                }
                return TyRef::new(Ty::None);
            }
            return self.container_method(name, got, args, recv, &Ty::ArrayOf(elem.clone()));
        }
        match ty {
            Ty::Array | Ty::ArrayOf(_) => {
                let elem = match ty {
                    Ty::ArrayOf(e) => Some(e.as_ref().clone()),
                    _ => None,
                };
                let arity = match name {
                    "len" | "pop" | "to_column" => (0, 0),
                    // `sort()` 自然序，`sort(cmp)` 自定义比较器（ADR-044）
                    "sort" => (0, 1),
                    // `sort_by(key)`：按键排（ADR-080）
                    "sort_by" => (1, 1),
                    "push" | "contains" | "remove" | "map" | "filter" | "flat_map" | "for_each" => {
                        (1, 1)
                    }
                    // `reduce(init, f)`：`f(累积, 元素)`（ADR-086）
                    "reduce" => (2, 2),
                    "insert" => (2, 2),
                    _ => {
                        self.owner.error(
                            format!(
                                "array has no method `{name}` (available: len / push / pop / contains / insert / remove / map / filter / for_each / flat_map / reduce / sort / sort_by / to_column)"
                            ),
                            recv.span,
                        );
                        return TyRef::new(Ty::Dynamic);
                    }
                };
                if got.len() < arity.0 || got.len() > arity.1 {
                    let want = if arity.0 == arity.1 {
                        format!("{} argument(s)", arity.0)
                    } else {
                        format!("{}..{} arguments", arity.0, arity.1)
                    };
                    self.owner.error(
                        format!("`array.{name}` takes {want}, got {}", got.len()),
                        recv.span,
                    );
                    return TyRef::new(Ty::Dynamic);
                }
                // 元素类型：`push` / `contains` 是第 0 个参数，`insert` 是第 1 个
                if let Some(e) = &elem {
                    let want = TyRef::new(e.clone());
                    match name {
                        "push" | "contains" => self.check_value(&got[0], &want, at(0), "argument"),
                        "insert" => self.check_value(&got[1], &want, at(1), "argument"),
                        _ => {}
                    }
                }
                // `map` / `filter` / `flat_map` / `sort(cmp)` / `sort_by(key)` /
                // `reduce(init, f)` 要的是函数，别的一律报。`reduce` 的函数在
                // 第 1 个参数（第 0 个是初值）。
                let fpos = if name == "reduce" { 1 } else { 0 };
                if matches!(
                    name,
                    "map" | "filter" | "flat_map" | "for_each" | "sort" | "sort_by" | "reduce"
                ) && let Some(g) = got.get(fpos)
                    && !matches!(g.ty, Ty::Func(_))
                    && !g.ty.is_dynamic()
                {
                    self.owner.error(
                        format!("`{name}` takes a function, found {}", g.ty.display()),
                        at(fpos),
                    );
                    return TyRef::new(Ty::Dynamic);
                }
                let elem_ref = |e: &Option<Ty>| match e {
                    Some(e) => TyRef {
                        ty: e.clone(),
                        nullable: true,
                    },
                    None => TyRef::new(Ty::Dynamic),
                };
                match name {
                    "len" => TyRef::new(Ty::Int),
                    "push" | "insert" => TyRef::new(Ty::None),
                    // `to_column()`：行式翻列式（ADR-090）。换的是排法，不是
                    // 装的东西 —— 元素类型照抄。
                    "to_column" => match &elem {
                        Some(e) => TyRef::new(Ty::ColumnOf(Box::new(e.clone()))),
                        None => TyRef::new(Ty::ColumnOf(Box::new(Ty::Dynamic))),
                    },
                    // `for_each(f)` 只要副作用，和 `push` 同一个约定（返回空）。
                    "for_each" => TyRef::new(Ty::None),
                    "contains" => TyRef::new(Ty::Bool),
                    // `pop` 空数组给 `None`，`remove` 越界是运行期错误
                    "pop" => elem_ref(&elem),
                    "remove" => match &elem {
                        Some(e) => TyRef::new(e.clone()),
                        None => TyRef::new(Ty::Dynamic),
                    },
                    // `sort` 原地改，没有返回值（和 `push` 同一个约定）。
                    // 比较器可选：给了就要求 `fn(T, T) -> int`（和 `Ord::cmp`
                    // 同口径，负数 / 0 / 正数表示大小）。
                    "sort" => {
                        if let Some(g) = got.first()
                            && let Ty::Func(Some(ft)) = &g.ty
                        {
                            if *ft.ret != Ty::Int && !ft.ret.is_dynamic() {
                                self.owner.error(
                                    format!(
                                        "the comparison function must return int (negative / 0 / positive), found {}",
                                        ft.ret.display()
                                    ),
                                    at(0),
                                );
                            }
                            // 元素类型是实参，形参是期望
                            if let Some(e) = &elem {
                                for p in &ft.params {
                                    self.check_value(
                                        &TyRef::new(e.clone()),
                                        &TyRef::new(p.clone()),
                                        at(0),
                                        "comparison function argument",
                                    );
                                }
                            }
                        }
                        TyRef::new(Ty::None)
                    }
                    // `map` 的元素类型取**函数返回值的推导结果**：`xs.map(|x|
                    // x + 1)` 里闭包的返回类型推不出（形参没标注），所以这里
                    // 通常退成 `array`；写成 `xs.map(f)`、`f` 有标注时就能推。
                    "map" => match got.first().and_then(|g| match &g.ty {
                        Ty::Func(Some(ft)) => Some(ft.ret.as_ref().clone()),
                        _ => None,
                    }) {
                        Some(ret) if !ret.is_dynamic() => {
                            TyRef::new(Ty::ArrayOf(Box::new(ret)))
                        }
                        _ => TyRef::new(Ty::Array),
                    },
                    // `filter` 元素类型不变，只要求函数返回 bool
                    "filter" => {
                        if let Some(g) = got.first()
                            && let Ty::Func(Some(ft)) = &g.ty
                            && *ft.ret != Ty::Bool
                            && !ft.ret.is_dynamic()
                        {
                            self.owner.error(
                                format!(
                                    "`filter` needs a function returning bool, found {}",
                                    ft.ret.display()
                                ),
                                at(0),
                            );
                        }
                        match &elem {
                            Some(e) => TyRef::new(Ty::ArrayOf(Box::new(e.clone()))),
                            None => TyRef::new(Ty::Array),
                        }
                    }
                    // `sort_by(key)` 也是原地改，返回 `None`。键函数的返回类型
                    // 静态上不管（`int` / `string` 都行，运行期按类比分）。
                    "sort_by" => TyRef::new(Ty::None),
                    // `flat_map(f)`：函数返回 `array<E>` 时结果是 `array<E>`，
                    // 推不出就退成裸 `array`（和 `map` 同一个口径）。
                    "flat_map" => match got.first().and_then(|g| match &g.ty {
                        Ty::Func(Some(ft)) => match ft.ret.as_ref() {
                            Ty::ArrayOf(e) => Some((**e).clone()),
                            _ => None,
                        },
                        _ => None,
                    }) {
                        Some(e) => TyRef::new(Ty::ArrayOf(Box::new(e))),
                        None => TyRef::new(Ty::Array),
                    },
                    // `reduce(init, f)` 的结果就是初值类型：函数返回什么静态上
                    // 不管（它要是能变类型，那也没法标注），初值给了就是它。
                    // 这也是"必须给初值"的另一个理由 —— 它同时定下了结果类型。
                    "reduce" => match got.first() {
                        Some(g) if !g.ty.is_dynamic() => TyRef::new(g.ty.clone()),
                        _ => TyRef::new(Ty::Dynamic),
                    },
                    _ => TyRef::new(Ty::Dynamic),
                }
            }
            Ty::Dict | Ty::DictOf(_, _) => {
                let (k, v) = match ty {
                    Ty::DictOf(k, v) => (Some(k.as_ref().clone()), Some(v.as_ref().clone())),
                    _ => (None, None),
                };
                let arity = match name {
                    "len" | "keys" | "values" | "entries" => 0,
                    "has" | "remove" | "merge" => 1,
                    // `get(k, default)`：默认值必须给（ADR-080）
                    "get" => 2,
                    _ => {
                        self.owner.error(
                            format!(
                                "dict has no method `{name}` (available: len / has / keys / values / entries / get / remove / merge)"
                            ),
                            recv.span,
                        );
                        return TyRef::new(Ty::Dynamic);
                    }
                };
                if got.len() != arity {
                    self.owner.error(
                        format!(
                            "`dict.{name}` takes {arity} argument(s), got {}",
                            got.len()
                        ),
                        recv.span,
                    );
                    return TyRef::new(Ty::Dynamic);
                }
                if name == "has" || name == "remove" || name == "get" {
                    if let Some(k) = &k {
                        self.check_value(&got[0], &TyRef::new(k.clone()), at(0), "argument");
                    }
                }
                // 默认值要和值类型同一条线：`dict<string, float>` 里给 `"x"`
                // 是写错了，不是"运行期再说"。`None` 单独放行 —— 那就是
                // 想要 `float?` 的写法。
                if name == "get"
                    && let (Some(vt), Some(d)) = (&v, got.get(1))
                    && d.ty != Ty::None
                {
                    self.check_value(d, &TyRef::new(vt.clone()), at(1), "default value");
                }
                let arr_of = |t: &Option<Ty>| match t {
                    Some(t) => Ty::ArrayOf(Box::new(t.clone())),
                    None => Ty::Array,
                };
                match name {
                    "len" => TyRef::new(Ty::Int),
                    "has" => TyRef::new(Ty::Bool),
                    // `remove` 给被删的值；键不在是 `None`，所以是可空的值类型
                    "remove" => match &v {
                        Some(v) => TyRef {
                            ty: v.clone(),
                            nullable: true,
                        },
                        None => TyRef::new(Ty::Dynamic),
                    },
                    // `keys` / `values` 返回按插入顺序的数组
                    "keys" => TyRef::new(arr_of(&k)),
                    "values" => TyRef::new(arr_of(&v)),
                    // `entries()`：`array<[键, 值]>`，一项是两元素数组（没有元组）
                    "entries" => TyRef::new(Ty::ArrayOf(Box::new(Ty::Array))),
                    // `merge(other)`：原地写，返回 `None`。要求 `other` 是字典；
                    // 键值类型都已知时逐项验一遍能赋进去（`dict<string, int>`
                    // 里塞 `dict<string, string>` 是写错了，不该等运行期）。
                    "merge" => {
                        if let Some(g) = got.first()
                            && !g.ty.is_dynamic()
                        {
                            match (&g.ty, &k, &v) {
                                (Ty::DictOf(ok, ov), Some(kk), Some(vv)) => {
                                    self.check_value(
                                        &TyRef::new((**ok).clone()),
                                        &TyRef::new(kk.clone()),
                                        at(0),
                                        "merged key",
                                    );
                                    self.check_value(
                                        &TyRef::new((**ov).clone()),
                                        &TyRef::new(vv.clone()),
                                        at(0),
                                        "merged value",
                                    );
                                }
                                (Ty::Dict | Ty::DictOf(_, _), _, _) => {}
                                _ => self.owner.error(
                                    format!("`dict.merge` takes a dict, found {}", g.ty.display()),
                                    at(0),
                                ),
                            }
                        }
                        TyRef::new(Ty::None)
                    }
                    // `get(k, default)`：键在给值、不在给默认值，**不插入**。
                    // 默认值是 `None` 时结果可空 —— 那正是"没有就算了"的写法。
                    "get" => match (&v, got.get(1)) {
                        (Some(vt), Some(d)) if d.ty == Ty::None => TyRef {
                            ty: vt.clone(),
                            nullable: true,
                        },
                        (Some(vt), _) => TyRef::new(vt.clone()),
                        _ => TyRef::new(Ty::Dynamic),
                    },
                    _ => TyRef::new(Ty::Dynamic),
                }
            }
            _ => TyRef::new(Ty::Dynamic),
        }
    }

    /// `x as T` 的静态面：只拦"必然失败"的那种。
    ///
    /// `as` 的主业是给 `any` 钉类型，那条路静态上一无所知，什么都不该拦。
    /// 但静态类型已经确定时，`as` 只有两种结局：恒真（冗余）或恒假（必然 panic）。
    /// 后者是目标写错了，丢到运行期等于把 bug 推迟到别处。
    fn cast_check(&mut self, got: &TyRef, want: &TyRef, span: Span) {
        // 不知道 —— 这正是 `as` 存在的理由
        if got.ty == Ty::Dynamic || want.ty == Ty::Dynamic {
            return;
        }
        // `None` 只进可空位
        if got.ty == Ty::None {
            if !want.nullable {
                self.cast_fails(got, want, span);
            }
            return;
        }
        match (&got.ty, &want.ty) {
            (Ty::Named(g), Ty::Named(w)) => {
                // `as Trait` 另有专门诊断：trait 没有运行期身份
                if self.owner.is_known_trait(w) || self.owner.same_named(g, w) {
                    return;
                }
                // trait 对象往下收窄到具体类型：静态说 `Shape`，值是 `Sq`，合法
                if self.owner.is_known_trait(g) {
                    return;
                }
                // 两边都是认识的 struct，名字不同必错
                if self.owner.known.is_struct(g) && self.owner.known.is_struct(w) {
                    self.cast_fails(got, want, span);
                }
            }
            (Ty::Named(_), _) | (_, Ty::Named(_)) => {
                // trait 目标交给上面那条专门诊断
                if let Ty::Named(w) = &want.ty
                    && self.owner.is_known_trait(w)
                {
                    return;
                }
                self.cast_fails(got, want, span);
            }
            _ => {
                // 内建类型之间不做数值提升：`3 as float` 在运行期必失败。
                // 目标是 `number` 时除外 —— 它就是"int 或 float"的纯标注。
                let numeric_mix = got.ty.is_numeric()
                    && want.ty.is_numeric()
                    && got.ty != want.ty
                    && want.ty != Ty::Number;
                if numeric_mix || !got.ty.compatible(&want.ty) {
                    self.cast_fails(got, want, span);
                }
            }
        }
    }

    fn cast_fails(&mut self, got: &TyRef, want: &TyRef, span: Span) {
        self.owner.error(
            format!(
                "`as` always fails: the static type here is {}, not {}",
                got.ty.display(),
                want.ty.display()
            ),
            span,
        );
    }

    /// 空容器字面量按期望类型实例化（ADR-024 的补充规则）。
    ///
    /// `[]` / `#{}` 不是"元素类型未知的值"，而是"元素类型留待上下文给定的
    /// 字面量"。所以 `let a: array<int> = []` 合法：标注把字面量定成
    /// `array<int>`，之后 `a.push("x")` 照样报。
    ///
    /// 只在**值本身是空字面量**时生效。`any`、无形状调用返回值这些真未知
    /// 仍然必须 `as`；嵌在非空字面量里的 `[]`（`[[], []]`）也不走这条。
    fn adopt_empty_literal(&self, got: &TyRef, e: &Expr, want: &TyRef) -> TyRef {
        match (&e.kind, &want.ty) {
            (ExprKind::Array(items), Ty::ArrayOf(t)) if items.is_empty() => {
                TyRef::new(Ty::ArrayOf(t.clone()))
            }
            // `let c: column<P> = []`：空列没有行，运行期推不出列的形状，
            // 标注就是唯一的形状来源（ADR-090 §6）。这里只放行**空**字面量；
            // 非空的 `[p1, p2]` 有真实类型 `array<P>`，翻列请显式 `.to_column()`。
            (ExprKind::Array(items), Ty::ColumnOf(t)) if items.is_empty() => {
                TyRef::new(Ty::ColumnOf(t.clone()))
            }
            (ExprKind::Dict(pairs), Ty::DictOf(k, v)) if pairs.is_empty() => {
                TyRef::new(Ty::DictOf(k.clone(), v.clone()))
            }
            _ => got.clone(),
        }
    }

    fn check_value(&mut self, got: &TyRef, want: &TyRef, span: Span, what: &str) {
        // 容器：元素/键值逐层查。`compatible` 对 `Named` vs `Named` 一律放行
        // （trait 分派要能收任何实现者），所以 `array<Shape>` 里塞未实现的类型
        // 以前是静默通过的 —— 这里递归走 `check_value` 才能触发 `impl_bound`。
        match (&got.ty, &want.ty) {
            (Ty::ArrayOf(g), Ty::ArrayOf(w)) => {
                let (g, w) = (TyRef::new((**g).clone()), TyRef::new((**w).clone()));
                self.check_value(&g, &w, span, what);
                return;
            }
            (Ty::DictOf(gk, gv), Ty::DictOf(wk, wv)) => {
                let (gk, wk) = (TyRef::new((**gk).clone()), TyRef::new((**wk).clone()));
                let (gv, wv) = (TyRef::new((**gv).clone()), TyRef::new((**wv).clone()));
                self.check_value(&gk, &wk, span, what);
                self.check_value(&gv, &wv, span, what);
                return;
            }
            _ => {}
        }
        // 容器：`array<int>` 是 `array` 的子类型，反向不是。
        //
        // `array` 的含义是"元素类型未知"，把它塞进要 `array<int>` 的位置，等于让
        // 接收方相信一个**没人验过**的承诺 —— 之后 `a[i]` 静默取到 `int`，实际可能
        // 是 string，错误一路推到运行期。所以这个方向必须显式 `as array<int>`，
        // 由 `as` 去逐个元素验（emit 侧会生成扫描循环）。
        match (&got.ty, &want.ty) {
            (Ty::Array, Ty::ArrayOf(_)) | (Ty::Dict, Ty::DictOf(..)) => {
                self.owner.error(
                    format!(
                        "{what} type mismatch: expected {}, found {} (element type unknown): add an `as {}` assertion so each element gets checked",
                        want.ty.display(),
                        got.ty.display(),
                        want.ty.display()
                    ),
                    span,
                );
                return;
            }
            _ => {}
        }
        // 空性（ADR-030）：`None` / 可能为 `None` 的值只能进可空位置。
        //
        // 这一条对 `any` 同样成立 —— `any` 是"任意**非空**值"，写它就是承诺
        // 不会给 `None`；未标注的类型是 `Dynamic + nullable`，所以不在这儿报。
        if !want.nullable && got.may_be_none() && want.ty != Ty::None {
            self.owner.error(
                format!(
                    "{what} type mismatch: expected {} (non-null), found something possibly None",
                    want.ty.display()
                ),
                span,
            );
            return;
        }
        // 走到这里 `None` 本身只剩下"往可空位置放"这一种合法去处。
        if got.ty == Ty::None {
            return;
        }
        // 具名类型先单独走：`Named` 在 `is_dynamic` 里算"dynamic"，会在这里被提前
        // 放行 —— 但它其实**有名字可比**。拼错的名字和传错的 struct 就在这一步拦下。
        if let (Ty::Named(g), Ty::Named(w)) = (&got.ty, &want.ty) {
            if !self.owner.same_named(g, w) {
                if self.owner.is_known_trait(w) {
                    // 期望 trait：查"这个类型实现了它吗"（§3.6.1）
                    if self.owner.impls_complete {
                        self.impl_bound(w, got, span);
                    }
                } else if self.owner.known.is_struct(g) && self.owner.known.is_struct(w) {
                    self.owner.error(
                        format!("{what} type mismatch: expected {w}, found {g}"),
                        span,
                    );
                }
                // 其余（外部类型 / 未知名）不猜：`KnownTypes::opaque` 里的名字
                // 身份要完整模块表才能定，那是模块图的活
                return;
            }
        }
        // 期望 `any`：收一切（这是唯一一个"什么都不查"的方向）。
        if want.ty == Ty::Dynamic {
            return;
        }
        // 实际推不出类型：不再静默放行。界限在于"未知要走到确定接口，
        // 必须由 `as` 断言把类型写出来"，否则就是静态检查被绕过。
        if got.ty == Ty::Dynamic {
            self.owner.error(
                format!(
                    "{what} type is unknown: it cannot be inferred here — to pass it to `{}`, add an `as {}` assertion",
                    want.ty.display(),
                    want.ty.display()
                ),
                span,
            );
            return;
        }
        // 空性已经在上面的守卫里处理过了，这里只比类型 ——
        // 可空位置不收"类型不对的可空值"（`int?` 依然不收 `string`）。
        // 内建值往 trait 里放：内建类型的内建能力（`Display` 之类）不在 impl 表里，
        // `impl_bound` 也对非具名值不作判断 —— 这里跟着放行，真错了是运行期分派失败。
        if let Ty::Named(w) = &want.ty
            && !matches!(got.ty, Ty::Named(_))
            && self.owner.is_known_trait(w)
        {
            return;
        }
        if !got.ty.compatible(&want.ty) {
            self.owner.error(
                format!(
                    "{what} type mismatch: expected {}, found {}",
                    want.ty.display(),
                    got.ty.display()
                ),
                span,
            );
        }
    }

    fn arithmetic(&mut self, op: rua_syntax::ast::BinOp, l: &TyRef, r: &TyRef, span: Span) {
        if l.is_dynamic() || r.is_dynamic() {
            return;
        }
        let str_add = op == rua_syntax::ast::BinOp::Add && l.ty == Ty::Str && r.ty == Ty::Str;
        if l.ty.is_numeric() && r.ty.is_numeric() || str_add {
            return;
        }
        self.owner.error(
            format!(
                "`{}` cannot be used with {} and {}",
                op.as_str(),
                l.ty.display(),
                r.ty.display()
            ),
            span,
        );
    }

    fn comparable(
        &mut self,
        l: &TyRef,
        r: &TyRef,
        op: rua_syntax::ast::BinOp,
        span: Span,
    ) {
        if l.is_dynamic() || r.is_dynamic() || l.ty.compatible(&r.ty) {
            return;
        }
        // `None` 和可空类型只有相等/不等有意义：`p == None` 就是判空，
        // 这是 `T?` 唯一的用法（没有 `Option` 之后更是如此）。
        if matches!(op, rua_syntax::ast::BinOp::Eq | rua_syntax::ast::BinOp::Ne) {
            let none_vs_nullable =
                (l.ty == Ty::None && r.nullable) || (r.ty == Ty::None && l.nullable);
            if none_vs_nullable {
                return;
            }
        }
        self.owner.error(
            format!("cannot compare {} and {}", l.ty.display(), r.ty.display()),
            span,
        );
    }
}
