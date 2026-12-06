//! 语法分析。
//!
//! 递归下降 + 表达式优先级爬升。设计取舍三条：
//!
//! 1. **错误不中断**：出错就地记诊断、跳到同步点继续，一次编译报出所有语法错误。
//! 2. **不做新行敏感**：语句用可选 `;` 分隔。代价是"上一行表达式结尾 + 下一行以 `-`/`(` 开头"
//!    会被读成同一个表达式；Rua 没有这种惯用写法，接受。
//! 3. **`if cond {` 与 `Name { .. }` 的歧义**：条件位置的 `{` 一定属于块，靠 `no_struct` 标记实现
//!    （Rust 同款解法）。

use rua_core::Span;

use crate::ast::*;
use crate::diagnostic::{Diagnostic, DiagnosticBag};
use crate::lexer::{Keyword as Kw, Lexer, Lit, Punct as P, StrLit, StrPart, Token, TokenKind};

const MAX_DEPTH: u32 = 128;

/// 解析入口集合。
pub fn parse_source(src: &str) -> (Module, DiagnosticBag) {
    let (tokens, mut bag) = Lexer::tokenize(src);
    let (module, pbag) = Parser::new(&tokens).parse_module();
    bag.extend(pbag.into_items());
    (module, bag)
}

/// 只解析一个表达式（字符串插值用）。
pub fn parse_expr_source(src: &str) -> (Option<Expr>, DiagnosticBag) {
    let (tokens, mut bag) = Lexer::tokenize(src);
    let mut p = Parser::new(&tokens);
    let e = p.parse_expr();
    if e.is_some() && !matches!(p.kind(), TokenKind::Eof) {
        let sp = p.span();
        p.err("表达式后有多余内容", sp);
    }
    bag.extend(p.bag.into_items());
    (e, bag)
}

/// 把一层 `mod a { ... }` 的项改名前缀成 `a::xxx`，返回可平铺的顶层项。
///
/// 为什么展平而不是新增 `Item::Mod`：Rua 的模块本来就是"名字前缀"模型
/// （`Function.name = "模块::函数"`），展平后 analysis / emit / VM 全都不用改。
/// 代价是 `mod` 内没有独立的 `use` 作用域 —— 这一点在 parser 里直接报错拦住。
fn prefix_items(items: Vec<Item>, prefix: &str, mod_pub: bool) -> Vec<Item> {
    // 本层定义的类型名：`impl` 的 target 命中它们时要一起加前缀
    // （`mod a { struct P {} impl P {} }` → target 变 `a::P`）
    let mut local: Vec<String> = Vec::new();
    for it in &items {
        match it {
            Item::Struct(s) => local.push(s.name.clone()),
            Item::Enum(e) => local.push(e.name.clone()),
            Item::Trait(t) => local.push(t.name.clone()),
            _ => {}
        }
    }
    let is_local = |n: &str| local.iter().any(|x| x == n);

    items
        .into_iter()
        .map(|it| match it {
            Item::Fn(mut f) => {
                f.name = format!("{prefix}::{}", f.name);
                // 父级私有 → 子级 `pub` 也出不去（与 Rust 一致）
                f.is_pub = f.is_pub && mod_pub;
                Item::Fn(f)
            }
            Item::Struct(mut s) => {
                s.name = format!("{prefix}::{}", s.name);
                s.is_pub = s.is_pub && mod_pub;
                Item::Struct(s)
            }
            Item::Enum(mut e) => {
                e.name = format!("{prefix}::{}", e.name);
                e.is_pub = e.is_pub && mod_pub;
                Item::Enum(e)
            }
            Item::Trait(mut t) => {
                t.name = format!("{prefix}::{}", t.name);
                t.is_pub = t.is_pub && mod_pub;
                Item::Trait(t)
            }
            Item::Impl(mut i) => {
                if is_local(&i.target) {
                    i.target = format!("{prefix}::{}", i.target);
                }
                Item::Impl(i)
            }
            Item::Use(u) => Item::Use(u),
            Item::TypeAlias(mut t) => {
                t.name = format!("{prefix}::{}", t.name);
                t.is_pub = t.is_pub && mod_pub;
                // 目标类型的名字**不加前缀**：`mod geo { type P = Point; }` 里的
                // `Point` 究竟是本层的 `geo::Point` 还是外层的 `Point`，展平后已无法
                // 区分。要求用户在 mod 内写全限定名，比猜一个更容易解释。
                Item::TypeAlias(t)
            }
        })
        .collect()
}

pub struct Parser<'a> {
    tokens: &'a [Token],
    pub pos: usize,
    bag: DiagnosticBag,
    /// 条件位置禁止 `Name { .. }` 被读成结构体字面量。
    no_struct: bool,
    /// `.ruai` 模式：允许只有声明没有函数体。
    pub stub_mode: bool,
    depth: u32,
}

impl<'a> Parser<'a> {
    pub fn new(tokens: &'a [Token]) -> Self {
        Self {
            tokens,
            pos: 0,
            bag: DiagnosticBag::new(),
            no_struct: false,
            stub_mode: false,
            depth: 0,
        }
    }

    pub fn stub(tokens: &'a [Token]) -> Self {
        let mut p = Self::new(tokens);
        p.stub_mode = true;
        p
    }

    // ------------------------------------------------------------ 基础

    fn kind(&self) -> &TokenKind {
        &self.tokens[self.pos.min(self.tokens.len() - 1)].kind
    }

    fn nth_kind(&self, n: usize) -> &TokenKind {
        &self.tokens[(self.pos + n).min(self.tokens.len() - 1)].kind
    }

    fn span(&self) -> Span {
        self.tokens[self.pos.min(self.tokens.len() - 1)].span
    }

    fn prev_span(&self) -> Span {
        if self.pos == 0 {
            Span::empty()
        } else {
            self.tokens[self.pos - 1].span
        }
    }

    fn at_eof(&self) -> bool {
        matches!(self.kind(), TokenKind::Eof)
    }

    fn at_punct(&self, p: P) -> bool {
        matches!(self.kind(), TokenKind::Punct(x) if *x == p)
    }

    fn at_kw(&self, k: Kw) -> bool {
        matches!(self.kind(), TokenKind::Keyword(x) if *x == k)
    }

    fn eat_punct(&mut self, p: P) -> bool {
        if self.at_punct(p) {
            self.bump();
            true
        } else {
            false
        }
    }

    fn eat_kw(&mut self, k: Kw) -> bool {
        if self.at_kw(k) {
            self.bump();
            true
        } else {
            false
        }
    }

    fn bump(&mut self) -> Token {
        let t = self.tokens[self.pos.min(self.tokens.len() - 1)].clone();
        if !matches!(t.kind, TokenKind::Eof) {
            self.pos += 1;
        }
        t
    }

    fn err(&mut self, msg: impl Into<String>, span: Span) {
        self.bag.push(Diagnostic::error(msg, span));
    }

    fn expect_punct(&mut self, p: P, ctx: &str) -> Option<Span> {
        if self.at_punct(p) {
            Some(self.bump().span)
        } else {
            let found = self.kind().describe();
            let sp = self.span();
            self.err(format!("{ctx}：期望 `{}`，实际是 {found}", p.as_str()), sp);
            None
        }
    }

    fn expect_ident(&mut self, ctx: &str) -> Option<(String, Span)> {
        match self.kind().clone() {
            TokenKind::Ident(s) => {
                let sp = self.bump().span;
                Some((s, sp))
            }
            TokenKind::Keyword(Kw::SelfValue) => {
                let sp = self.bump().span;
                Some(("self".to_string(), sp))
            }
            other => {
                let sp = self.span();
                self.err(format!("{ctx}：期望标识符，实际是 {}", other.describe()), sp);
                None
            }
        }
    }

    // ------------------------------------------------------------ module

    pub fn parse_module(mut self) -> (Module, DiagnosticBag) {
        let start = self.span();
        let mut items = Vec::new();

        while !self.at_eof() {
            let before = self.pos;
            let mut is_pub = false;
            while self.at_kw(Kw::Pub) {
                let sp = self.bump().span;
                if is_pub {
                    self.err("重复的 `pub`", sp);
                }
                is_pub = true;
            }
            if let Some(mut v) = self.parse_one_item(is_pub) {
                items.append(&mut v);
            }
            if self.pos == before {
                self.bump();
                self.recover_item();
            }
        }

        (
            Module {
                items,
                span: start.to(self.prev_span()),
            },
            self.bag,
        )
    }

    /// 解析一个 item，返回 0..n 个顶层项 —— 多个是因为 `mod` 会展开成前缀名。
    fn parse_one_item(&mut self, is_pub: bool) -> Option<Vec<Item>> {
        match self.kind() {
            TokenKind::Keyword(Kw::Use) => self.parse_use().map(|u| vec![Item::Use(u)]),
            TokenKind::Keyword(Kw::Fn) => self
                .parse_fn_item(is_pub, false)
                .map(|f| vec![Item::Fn(f)]),
            // `async fn` —— `async` 只是 `fn` 前面的修饰（ADR-067）。
            TokenKind::Keyword(Kw::Async) => {
                self.bump();
                if !self.at_kw(Kw::Fn) {
                    let sp = self.span();
                    self.err("`async` 只能用在 `fn` 前面：写 `async fn name(...)`", sp);
                    return None;
                }
                self.parse_fn_item(is_pub, true).map(|f| vec![Item::Fn(f)])
            }
            TokenKind::Keyword(Kw::Struct) => self.parse_struct(is_pub).map(|s| vec![Item::Struct(s)]),
            TokenKind::Keyword(Kw::Enum) => self.parse_enum(is_pub).map(|e| vec![Item::Enum(e)]),
            TokenKind::Keyword(Kw::Trait) => self.parse_trait(is_pub).map(|t| vec![Item::Trait(t)]),
            TokenKind::Keyword(Kw::Impl) => {
                if is_pub {
                    let sp = self.span();
                    self.err(
                        "`impl` 不需要 `pub`：可见性由 trait 与目标类型本身决定",
                        sp,
                    );
                }
                self.parse_impl().map(|i| vec![Item::Impl(i)])
            }
            TokenKind::Keyword(Kw::Mod) => self.parse_mod(is_pub),
            TokenKind::Keyword(Kw::Type) => {
                self.parse_type_alias(is_pub).map(|t| vec![Item::TypeAlias(t)])
            }
            other => {
                let sp = self.span();
                let d = other.describe();
                self.err(
                    format!("期望 item（use / fn / struct / enum / trait / impl / mod / type），实际是 {d}"),
                    sp,
                );
                None
            }
        }
    }

    /// `mod a { ... }` —— **内联命名空间**，编译期展平成名字前缀 `a::`。
    ///
    /// 只有这一种形态。`mod a;` 明确不支持：Rua 的模块由文件决定（同名文件或同名目录），
    /// 再加声明会出现"文件在、没声明"这种第二种失效方式，见 ADR-011。
    ///
    /// 展开规则：
    /// * `fn` / `struct` / `enum` / `trait` 的**名字**加 `a::` 前缀；
    /// * `impl` 的 target 若指向本层定义的类型，同样加前缀；
    /// * 可见性折合：`mod_pub && item_pub` —— 私有 mod 里的 `pub fn` 出不去，
    ///   这与 Rust 一致（父级不可见，子级 pub 也白搭）。
    /// * `use` 在 mod 内暂不支持：展平后它没有独立作用域，放进去只会污染外层。
    fn parse_mod(&mut self, mod_pub: bool) -> Option<Vec<Item>> {
        self.bump(); // mod
        let (name, _) = self.expect_ident("模块名")?;

        if !self.at_punct(P::LBrace) {
            let sp = self.span();
            self.err(
                "只支持内联模块 `mod a { ... }`。Rua 的模块由文件决定，\
                 不需要 `mod a;` 声明 —— 见 ADR-011",
                sp,
            );
            // 吃掉 `;`，否则外层会再报一次"期望 item"，一句话错两遍
            if self.at_punct(P::Semi) {
                self.bump();
            }
            return None;
        }
        self.bump(); // {

        let mut items = Vec::new();
        while !self.at_eof() && !self.at_punct(P::RBrace) {
            let before = self.pos;
            let mut is_pub = false;
            while self.at_kw(Kw::Pub) {
                let sp = self.bump().span;
                if is_pub {
                    self.err("重复的 `pub`", sp);
                }
                is_pub = true;
            }
            if self.at_punct(P::RBrace) {
                break;
            }
            if self.at_kw(Kw::Use) {
                let sp = self.span();
                self.err(
                    "`mod` 内暂不支持 `use`：展平后它没有独立作用域。\
                     写在文件顶层，或直接用全限定名 `a::f()` 调用",
                    sp,
                );
                self.parse_use();
                if self.pos == before {
                    self.bump();
                }
                continue;
            }
            if let Some(mut v) = self.parse_one_item(is_pub) {
                items.append(&mut v);
            }
            if self.pos == before {
                self.bump();
                self.recover_item();
            }
        }

        if !self.eat_punct(P::RBrace) {
            let sp = self.span();
            self.err("`mod` 缺少 `}`", sp);
        }

        // `pub` 在内联 mod 里**没有落点**：展平后项名是 `a::f`，同文件内任何名字
        // 都能直接调（私有也调得到），跨文件 `use a::f` 又进不来（`a` 里没有 `f`，
        // 只有 `a::f`）。写它只会让人以为有可见性边界。与其留个空转的关键字，
        // 不如当场说清楚。
        if mod_pub {
            let sp = self.prev_span();
            self.err(
                "内联 `mod` 不支持 `pub`：它在编译期被展平成 `a::名字`，没有独立的\
                 可见性边界。去掉 `pub`；要跨文件复用，把它拆成单独的 `a.rua`",
                sp,
            );
        }
        for it in &items {
            let pub_span = match it {
                Item::Fn(f) if f.is_pub => Some(f.span),
                Item::Struct(s) if s.is_pub => Some(s.span),
                Item::Enum(e) if e.is_pub => Some(e.span),
                Item::Trait(t) if t.is_pub => Some(t.span),
                Item::TypeAlias(t) if t.is_pub => Some(t.span),
                _ => None,
            };
            if let Some(sp) = pub_span {
                self.err(
                    "内联 `mod` 不支持 `pub`：展平后同文件里私有项也能直接调、\
                     跨文件又 `use` 不进来，`pub` 在这里不起作用。去掉它；\
                     要跨文件复用，把这个模块拆成单独的文件",
                    sp,
                );
            }
        }

        Some(prefix_items(items, &name, mod_pub))
    }

    /// 跳到下一个 item 的起点。只用于顶层，函数体内部有各自的恢复点。
    fn recover_item(&mut self) {
        while !self.at_eof() {
            if matches!(
                self.kind(),
                TokenKind::Keyword(Kw::Use)
                    | TokenKind::Keyword(Kw::Fn)
                    | TokenKind::Keyword(Kw::Struct)
                    | TokenKind::Keyword(Kw::Enum)
                    | TokenKind::Keyword(Kw::Trait)
                    | TokenKind::Keyword(Kw::Impl)
                    | TokenKind::Keyword(Kw::Mod)
                    | TokenKind::Keyword(Kw::Type)
            ) {
                return;
            }
            self.bump();
        }
    }

    /// `use` 的三种形态（路径分隔符是 `::`，不是 `.`）：
    ///
    /// * `use a;` —— 绑模块名
    /// * `use a::Shape;` / `use a::Shape as S;` —— 引入单个项
    /// * `use a::{ Shape, Bell as B };` —— 引入多个
    ///
    /// `use a::b;` 里的 `b` 是模块还是项，语法层**不判断**：`a::b` 若是一个模块就绑模块，
    /// 否则就是 `a` 里的项 `b`。判定需要模块表，属于名字解析（`rua-analysis::collect`）。
    fn parse_use(&mut self) -> Option<UseDecl> {
        let start = self.bump().span; // use
        let (first, _) = self.expect_ident("use 路径")?;
        let mut path = vec![first];
        let mut items: Option<Vec<UseItem>> = None;

        loop {
            if !self.at_punct(P::PathSep) {
                break;
            }
            self.bump(); // ::
            if self.at_punct(P::LBrace) {
                self.bump();
                items = Some(self.parse_use_items()?);
                break;
            }
            if self.at_punct(P::Star) {
                let sp = self.span();
                self.bump();
                self.err(
                    "不支持 `use ...::*`：逐个列出要引入的项，或 `use 模块;` 后写全限定名",
                    sp,
                );
                break;
            }
            let (seg, _) = self.expect_ident("use 路径")?;
            path.push(seg);
        }

        let mut alias = None;
        if self.at_kw(Kw::As) {
            self.bump();
            if let Some((a, _)) = self.expect_ident("别名") {
                alias = Some(a);
            }
        }

        let end = self.prev_span();
        // `use` 是唯一需要 `;` 的顶层项：`fn` / `struct` / `impl` 自带块边界，
        // `use` 没有，不给它分号就只能靠"换行即结束"，那会和 §2.6 的分号规则打架。
        if !self.eat_punct(P::Semi) {
            self.err("`use` 语句必须以 `;` 结束", end);
        }

        Some(UseDecl {
            path,
            items,
            alias,
            span: start.to(self.prev_span()),
        })
    }

    /// `{ Shape, Bell as B, }`
    fn parse_use_items(&mut self) -> Option<Vec<UseItem>> {
        let mut items = Vec::new();
        while !self.at_punct(P::RBrace) && !self.at_eof() {
            let (name, ns) = match self.expect_ident("use 项") {
                Some(v) => v,
                None => {
                    self.bump();
                    continue;
                }
            };
            let mut alias = None;
            if matches!(self.kind(), TokenKind::Ident(s) if s == "as") {
                self.bump();
                if let Some((a, _)) = self.expect_ident("别名") {
                    alias = Some(a);
                }
            }
            items.push(UseItem {
                name,
                alias,
                span: ns,
            });
            if !self.eat_punct(P::Comma) {
                break;
            }
        }
        self.expect_punct(P::RBrace, "use 项列表")?;
        Some(items)
    }

    fn parse_fn(&mut self) -> Option<FnDecl> {
        self.parse_fn_impl(false, false, false)
    }

    /// 顶层 `fn`：只有它可能带 `pub` / `async`。
    fn parse_fn_item(&mut self, is_pub: bool, is_async: bool) -> Option<FnDecl> {
        self.parse_fn_impl(false, is_pub, is_async)
    }

    /// `sig_only`：trait 方法只写签名。此时缺函数体不算错。
    fn parse_fn_impl(&mut self, sig_only: bool, is_pub: bool, is_async: bool) -> Option<FnDecl> {
        let start = self.bump().span; // fn
        let (name, _) = self.expect_ident("函数名")?;
        let params = self.parse_params()?;
        let ret = if self.eat_punct(P::Arrow) {
            self.parse_type()
        } else {
            None
        };

        let body = if self.at_punct(P::LBrace) {
            self.parse_block()
        } else if sig_only || self.stub_mode {
            None
        } else {
            let sp = self.span();
            self.err("缺少函数体（`.ruai` 声明请用 stub 模式解析）", sp);
            None
        };

        Some(FnDecl {
            is_pub,
            is_async,
            name,
            params,
            ret,
            body,
            span: start.to(self.prev_span()),
        })
    }

    fn parse_params(&mut self) -> Option<Vec<Param>> {
        self.expect_punct(P::LParen, "参数列表")?;
        let mut params = Vec::new();
        while !self.at_punct(P::RParen) && !self.at_eof() {
            let before = self.pos;
            if let Some(p) = self.parse_param() {
                params.push(p);
            }
            if self.pos == before {
                self.bump();
            }
            if !self.eat_punct(P::Comma) {
                break;
            }
        }
        // 缺 `)` 时**报错但继续**：这里一路 `?` 返回会让整个函数体落到顶层
        // 重新解析，读者看到的是"期望 item，实际是 `{`"，比原错难懂十倍。
        if !self.eat_punct(P::RParen) {
            let sp = self.span();
            self.err(
                format!("参数列表：期望 `)`，实际是 {}", self.kind().describe()),
                sp,
            );
            while !self.at_eof()
                && !self.at_punct(P::RParen)
                && !self.at_punct(P::LBrace)
                && !self.at_punct(P::Semi)
            {
                self.bump();
            }
            self.eat_punct(P::RParen);
        }
        Some(params)
    }

    fn parse_param(&mut self) -> Option<Param> {
        // `self` 是参数，不是特殊语法：它占槽 0，与 `Call` 的 arg0 同义。
        // 写出来是为了签名自解释 —— 隐式 self 让"这方法要不要接收者"看不出来。
        if matches!(
            self.kind(),
            TokenKind::Keyword(crate::lexer::Keyword::SelfValue)
        ) {
            let ns = self.span();
            self.bump();
            if self.at_punct(P::Colon) {
                let sp = self.span();
                self.err(
                    "`self` 的类型由 `impl` 的目标决定，不要写标注",
                    sp,
                );
                self.bump();
                self.parse_type();
            }
            return Some(Param {
                name: "self".to_string(),
                ty: None,
                span: ns.to(self.prev_span()),
            });
        }
        let (name, ns) = self.expect_ident("参数名")?;
        let ty = if self.eat_punct(P::Colon) {
            self.parse_type()
        } else {
            None
        };
        Some(Param {
            name,
            ty,
            span: ns.to(self.prev_span()),
        })
    }

    /// `ident (:: ident)*`，返回段列表与 span。全限定名（`a::Shape`）与裸名共用这条路径。
    fn parse_path_segs(&mut self, what: &str) -> Option<(Vec<String>, Span)> {
        let (first, ns) = self.expect_ident(what)?;
        let mut segs = vec![first];
        let mut span = ns;
        while self.eat_punct(P::PathSep) {
            let (seg, ns) = self.expect_ident(what)?;
            segs.push(seg);
            span = span.to(ns);
        }
        if self.at_punct(P::Dot) {
            let sp = self.span();
            self.err("路径分隔符是 `::`，不是 `.`", sp);
        }
        Some((segs, span))
    }

    fn parse_type(&mut self) -> Option<TypeRef> {
        let start = self.span();
        if self.eat_kw(Kw::Dyn) {
            let (segs, ns) = self.parse_path_segs("trait 名")?;
            return Some(TypeRef {
                name: segs.join("::"),
                nullable: false,
                is_dyn: true,
                args: Vec::new(),
                fn_sig: None,
                span: start.to(ns),
            });
        }

        // `f: "任意文字"` —— **纯注解**：编译器什么都不知道，连"这是函数"都不假设。
        //
        // 想写完全自由的说明（不管括号、不管词法结构）就用它。字符串内容一个
        // token 都不解析，AST 里只留一个"动态"占位，所以它对检查毫无贡献。
        if let TokenKind::Str(_) = self.kind() {
            self.bump();
            let nullable = self.eat_punct(P::Question);
            return Some(TypeRef {
                name: String::new(),
                nullable,
                is_dyn: false,
                args: Vec::new(),
                fn_sig: None,
                span: start.to(self.prev_span()),
            });
        }

        // `None` 既是值也是类型名，所以按类型解析时要认关键字
        let name = match self.kind().clone() {
            TokenKind::Ident(_) => {
                let (segs, _) = self.parse_path_segs("类型名")?;
                segs.join("::")
            }
            TokenKind::Keyword(Kw::NoneLit) => {
                self.bump();
                "None".to_string()
            }
            TokenKind::Keyword(Kw::SelfValue) => {
                self.bump();
                "self".to_string()
            }
            other => {
                let sp = self.span();
                self.err(format!("期望类型名，实际是 {}", other.describe()), sp);
                return None;
            }
        };

        // `function(int) -> int`：形状**保留下来**，参与检查（ADR-020）。
        //
        // 旧设计（§3.7.1 第二档）是"形状只给人看"，理由是"半截的检查比没有
        // 检查更伤人"。反过来同样成立：能标形状就该查 —— 标了不查等于骗人。
        // 所以现在参数表按普通类型引用解析，写错就报。想彻底不查就写字符串：
        // `f: "function(int) -> int"`（第三档）。
        // `c_function(int) -> int`（ADR-069）走同一条：形状一样，只是这个类型
        // 表示"C 函数指针"，赋值与调用点的规矩不同（见 `Ty::Func::is_extern`）。
        if (name == "function" || name == "c_function") && self.at_punct(P::LParen) {
            let sig = self.parse_fn_type_sig()?;
            // 签名里各参数、返回类型各自吃掉了自己的 `?`，这里的 `?` 属于函数值本身
            let nullable = self.eat_punct(P::Question);
            return Some(TypeRef {
                name,
                nullable,
                is_dyn: false,
                args: Vec::new(),
                fn_sig: Some(Box::new(sig)),
                span: start.to(self.prev_span()),
            });
        }

        // 容器实参：`array<int>` / `dict<string, Point>`（ADR-013）。
        // **只做静态检查，运行期无表示变化** —— 见 `TypeRef::args` 的注释。
        let mut args = Vec::new();
        if self.at_punct(P::Lt) {
            self.bump();
            loop {
                let Some(t) = self.parse_type() else { break };
                args.push(t);
                if !self.eat_punct(P::Comma) {
                    break;
                }
            }
            if !self.eat_punct(P::Gt) {
                let sp = self.span();
                self.err("类型参数缺少 `>`", sp);
            }
        }

        let nullable = self.eat_punct(P::Question);
        Some(TypeRef {
            name,
            nullable,
            is_dyn: false,
            args,
            fn_sig: None,
            span: start.to(self.prev_span()),
        })
    }

    /// `(int, string) -> int`：函数类型的形状（ADR-020）。
    ///
    /// 参数表按普通类型引用解析，所以**乱写会报错** —— 形状是契约，不是注释。
    /// 返回类型可以不写（`function(int)`），不写就不参与比对。
    fn parse_fn_type_sig(&mut self) -> Option<FnTypeRef> {
        let open = self.span();
        self.bump(); // `(`，调用方已经确认在这里
        let mut params = Vec::new();
        if !self.at_punct(P::RParen) {
            loop {
                let Some(t) = self.parse_type() else {
                    return None;
                };
                params.push(t);
                if !self.eat_punct(P::Comma) {
                    break;
                }
                // 尾逗号：`function(int,)`
                if self.at_punct(P::RParen) {
                    break;
                }
            }
        }
        if !self.eat_punct(P::RParen) {
            let sp = self.span();
            self.err("函数类型的参数表没有闭合", open.to(sp));
            return None;
        }
        let ret = if self.eat_punct(P::Arrow) {
            self.parse_type()
        } else {
            None
        };
        Some(FnTypeRef { params, ret })
    }

    /// `type A = B;` —— 编译期类型别名（ADR-014）。
    ///
    /// 只认这一种形态：没有泛型参数、没有 `where`、没有新类型。别名的全部语义
    /// 就是"写下这个名字的地方，等于写下目标类型"—— 分析阶段展开，运行期不留痕迹。
    fn parse_type_alias(&mut self, is_pub: bool) -> Option<TypeAliasDecl> {
        let start = self.bump().span; // type
        let (name, _) = self.expect_ident("类型别名")?;
        if !self.eat_punct(P::Eq) {
            let sp = self.span();
            self.err("类型别名必须写 `= 目标类型`", sp);
            self.skip_to(&[P::Semi]);
            self.eat_punct(P::Semi);
            return None;
        }
        let ty = match self.parse_type() {
            Some(t) => t,
            None => {
                self.skip_to(&[P::Semi]);
                self.eat_punct(P::Semi);
                return None;
            }
        };
        if !self.eat_punct(P::Semi) {
            let sp = self.span();
            self.err("类型别名末尾要 `;`", sp);
        }
        Some(TypeAliasDecl {
            is_pub,
            name,
            ty,
            span: start.to(self.prev_span()),
        })
    }

    fn parse_struct(&mut self, is_pub: bool) -> Option<StructDecl> {        let start = self.bump().span; // struct
        let (name, _) = self.expect_ident("struct 名")?;
        let fields = self.parse_fields()?;
        Some(StructDecl {
            is_pub,
            name,
            fields,
            span: start.to(self.prev_span()),
        })
    }

    /// `{ name: Type (= default)? , .. }`
    fn parse_fields(&mut self) -> Option<Vec<FieldDecl>> {
        self.expect_punct(P::LBrace, "字段列表")?;
        let mut fields = Vec::new();
        while !self.at_punct(P::RBrace) && !self.at_eof() {
            let before = self.pos;
            let (name, ns) = match self.expect_ident("字段名") {
                Some(v) => v,
                None => {
                    self.bump();
                    self.skip_to(&[P::Comma, P::RBrace]);
                    self.eat_punct(P::Comma);
                    continue;
                }
            };
            let ty = match self.expect_punct(P::Colon, "字段类型").and_then(|_| self.parse_type()) {
                Some(t) => t,
                None => {
                    self.skip_to(&[P::Comma, P::RBrace]);
                    self.eat_punct(P::Comma);
                    continue;
                }
            };
            let default = if self.eat_punct(P::Eq) {
                self.parse_expr()
            } else {
                None
            };
            fields.push(FieldDecl {
                name,
                ty,
                default,
                span: ns.to(self.prev_span()),
            });
            if self.pos == before {
                self.bump();
            }
            if !self.eat_punct(P::Comma) {
                break;
            }
        }
        self.expect_punct(P::RBrace, "字段列表")?;
        Some(fields)
    }

    fn parse_enum(&mut self, is_pub: bool) -> Option<EnumDecl> {
        let start = self.bump().span; // enum
        let (name, _) = self.expect_ident("enum 名")?;
        self.expect_punct(P::LBrace, "变体列表")?;
        let mut variants = Vec::new();
        while !self.at_punct(P::RBrace) && !self.at_eof() {
            let before = self.pos;
            let (vname, vs) = match self.expect_ident("变体名") {
                Some(v) => v,
                None => {
                    self.bump();
                    self.skip_to(&[P::Comma, P::RBrace]);
                    self.eat_punct(P::Comma);
                    continue;
                }
            };
            let kind = if self.at_punct(P::LParen) {
                self.bump();
                let mut tys = Vec::new();
                while !self.at_punct(P::RParen) && !self.at_eof() {
                    if let Some(t) = self.parse_type() {
                        tys.push(t);
                    }
                    if !self.eat_punct(P::Comma) {
                        break;
                    }
                }
                self.expect_punct(P::RParen, "变体负载类型")?;
                VariantKind::Tuple(tys)
            } else if self.at_punct(P::LBrace) {
                VariantKind::Struct(self.parse_fields()?)
            } else {
                VariantKind::Unit
            };
            variants.push(Variant {
                name: vname,
                kind,
                span: vs.to(self.prev_span()),
            });
            if self.pos == before {
                self.bump();
            }
            if !self.eat_punct(P::Comma) {
                break;
            }
        }
        self.expect_punct(P::RBrace, "变体列表")?;
        Some(EnumDecl {
            is_pub,
            name,
            variants,
            span: start.to(self.prev_span()),
        })
    }

    fn parse_trait(&mut self, is_pub: bool) -> Option<TraitDecl> {
        let start = self.bump().span; // trait
        let (name, _) = self.expect_ident("trait 名")?;
        self.expect_punct(P::LBrace, "trait 体")?;
        let mut methods = Vec::new();
        while !self.at_punct(P::RBrace) && !self.at_eof() {
            if self.at_kw(Kw::Fn) {
                // trait 方法：只声明，不实现（ADR-002：没有默认方法）
                if let Some(f) = self.parse_fn_impl(true, false, false) {
                    if f.body.is_some() {
                        let sp = f.span;
                        self.err("trait 方法不能有函数体（Rua 不做默认方法）", sp);
                    }
                    methods.push(TraitMethod {
                        name: f.name,
                        params: f.params,
                        ret: f.ret,
                        span: f.span,
                    });
                }
            } else {
                let sp = self.span();
                let d = self.kind().describe();
                self.err(format!("trait 体里只允许方法声明，实际是 {d}"), sp);
                self.bump();
                self.skip_to(&[P::RBrace]);
            }
        }
        self.expect_punct(P::RBrace, "trait 体")?;
        Some(TraitDecl {
            is_pub,
            name,
            methods,
            span: start.to(self.prev_span()),
        })
    }

    fn parse_impl(&mut self) -> Option<ImplDecl> {
        let start = self.bump().span; // impl
        let (seg, _) = self.parse_path_segs("impl 目标")?;
        let first = seg.join("::");
        let (trait_name, target) = if self.eat_kw(Kw::For) {
            let (tsegs, _) = self.parse_path_segs("impl 的目标类型")?;
            (Some(first), tsegs.join("::"))
        } else {
            (None, first)
        };

        self.expect_punct(P::LBrace, "impl 体")?;
        let mut fns = Vec::new();
        while !self.at_punct(P::RBrace) && !self.at_eof() {
            let before = self.pos;
            if self.at_kw(Kw::Fn) {
                if let Some(f) = self.parse_fn() {
                    fns.push(f);
                }
            } else {
                let sp = self.span();
                let d = self.kind().describe();
                self.err(format!("impl 体里只允许方法实现，实际是 {d}"), sp);
                self.bump();
                self.skip_to(&[P::RBrace]);
            }
            if self.pos == before {
                self.bump();
            }
        }
        self.expect_punct(P::RBrace, "impl 体")?;

        Some(ImplDecl {
            trait_name,
            target,
            fns,
            span: start.to(self.prev_span()),
        })
    }

    /// 跳到指定标点之一（不消费）。
    fn skip_to(&mut self, stops: &[P]) {
        while !self.at_eof() {
            if let TokenKind::Punct(p) = self.kind() {
                if stops.contains(p) {
                    return;
                }
            }
            self.bump();
        }
    }

    // ------------------------------------------------------------ 语句

    /// 块内语句规则（v1 硬规则，见设计文档 §2.6）：
    ///
    /// * `let` 必须以 `;` 结束；
    /// * 值语句必须以 `;` 结束；
    /// * 例外一：块尾表达式（后面紧跟 `}`）可以省略 `;`，它是块的值；
    /// * 例外二：块状表达式（`if` / `while` / `loop` / `for` / `match` / `{}`）
    ///   自带边界，不要求 `;`（Rust 同款）。
    fn parse_block(&mut self) -> Option<Block> {
        let start = self.expect_punct(P::LBrace, "块")?;
        let saved = self.no_struct;
        self.no_struct = false;

        let mut stmts = Vec::new();
        while !self.at_punct(P::RBrace) && !self.at_eof() {
            let before = self.pos;

            if self.at_kw(Kw::Let) {
                if let Some(l) = self.parse_let() {
                    stmts.push(Stmt::Let(l));
                }
                if !self.eat_punct(P::Semi) {
                    let sp = self.span();
                    self.err("`let` 语句必须以 `;` 结束", sp);
                    self.skip_to(&[P::Semi, P::RBrace]);
                    self.eat_punct(P::Semi);
                }
            } else if let Some(e) = self.parse_expr() {
                let block_like = is_block_like(&e);
                let at_tail = self.at_punct(P::RBrace);
                let has_semi = self.eat_punct(P::Semi);
                stmts.push(Stmt::Value {
                    expr: e,
                    semi: has_semi,
                });

                if !has_semi && !block_like && !at_tail {
                    let sp = self.span();
                    self.err("语句之间需要 `;`（块尾表达式可省略）", sp);
                    self.skip_to(&[P::Semi, P::RBrace]);
                    self.eat_punct(P::Semi);
                }
            }

            if self.pos == before {
                // 无法前进：报一次，跳到下一个可能的语句边界
                let sp = self.span();
                let d = self.kind().describe();
                self.err(format!("无法解析的语句，遇到 {d}"), sp);
                self.bump();
                self.skip_to(&[P::Semi, P::RBrace]);
                self.eat_punct(P::Semi);
            }
        }

        let end = self.expect_punct(P::RBrace, "块结尾")?;
        self.no_struct = saved;
        Some(Block {
            stmts,
            span: start.to(end),
        })
    }

    fn parse_let(&mut self) -> Option<LetStmt> {
        let start = self.bump().span; // let
        let (name, _) = self.expect_ident("变量名")?;
        let ty = if self.eat_punct(P::Colon) {
            self.parse_type()
        } else {
            None
        };
        if !self.eat_punct(P::Eq) {
            let sp = self.span();
            self.err("let 需要初始值：`let x = expr`", sp);
            return None;
        }
        let value = self.parse_expr()?;
        Some(LetStmt {
            name,
            ty,
            value,
            span: start.to(self.prev_span()),
        })
    }

    // ------------------------------------------------------------ 表达式

    pub fn parse_expr(&mut self) -> Option<Expr> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            self.depth -= 1;
            let sp = self.span();
            self.err("表达式嵌套过深", sp);
            return None;
        }
        let r = self.parse_assign();
        self.depth -= 1;
        r
    }

    fn parse_assign(&mut self) -> Option<Expr> {
        let lhs = self.parse_range()?;
        let op = match self.kind() {
            TokenKind::Punct(P::Eq) => Some(AssignOp::Assign),
            TokenKind::Punct(P::PlusEq) => Some(AssignOp::AddAssign),
            TokenKind::Punct(P::MinusEq) => Some(AssignOp::SubAssign),
            TokenKind::Punct(P::StarEq) => Some(AssignOp::MulAssign),
            TokenKind::Punct(P::SlashEq) => Some(AssignOp::DivAssign),
            TokenKind::Punct(P::PercentEq) => Some(AssignOp::RemAssign),
            _ => None,
        };
        if let Some(op) = op {
            self.bump();
            let value = self.parse_assign()?;
            let span = lhs.span.to(value.span);
            return Some(Expr::new(
                ExprKind::Assign {
                    op,
                    target: Box::new(lhs),
                    value: Box::new(value),
                },
                span,
            ));
        }
        Some(lhs)
    }

    fn parse_range(&mut self) -> Option<Expr> {
        let lhs = self.parse_or()?;
        let inclusive = match self.kind() {
            TokenKind::Punct(P::DotDot) => false,
            TokenKind::Punct(P::DotDotEq) => true,
            _ => return Some(lhs),
        };
        self.bump();
        let end = if self.can_start_expr() && !self.at_punct(P::LBrace) {
            self.parse_or()?
        } else {
            return Some(Expr::new(
                ExprKind::Range {
                    start: Some(Box::new(lhs)),
                    end: None,
                    inclusive,
                },
                self.prev_span(),
            ));
        };
        let span = self.prev_span();
        Some(Expr::new(
            ExprKind::Range {
                start: Some(Box::new(lhs)),
                end: Some(Box::new(end)),
                inclusive,
            },
            span,
        ))
    }

    fn parse_or(&mut self) -> Option<Expr> {
        let mut lhs = self.parse_and()?;
        while self.eat_punct(P::OrOr) {
            let rhs = self.parse_and()?;
            let span = lhs.span.to(rhs.span);
            lhs = Expr::new(
                ExprKind::Binary {
                    op: BinOp::Or,
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                },
                span,
            );
        }
        Some(lhs)
    }

    fn parse_and(&mut self) -> Option<Expr> {
        let mut lhs = self.parse_cmp()?;
        while self.eat_punct(P::AndAnd) {
            let rhs = self.parse_cmp()?;
            let span = lhs.span.to(rhs.span);
            lhs = Expr::new(
                ExprKind::Binary {
                    op: BinOp::And,
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                },
                span,
            );
        }
        Some(lhs)
    }

    /// 比较不可链式（`a < b < c` 报错），与 Rust 一致。
    fn parse_cmp(&mut self) -> Option<Expr> {
        let mut lhs = self.parse_bitor()?;

        // `x has Trait`（ADR-018）。`has` 是**上下文关键字**：只在"表达式后面
        // 紧跟"这个位置生效，变量名照样能叫 `has`，`d.has("k")` 照旧 ——
        // `.` 后面走方法名，不会进这个分支。
        //
        // 行首的 `has` 不接续（和 `-` 同一规则）：它更可能是个新语句的开头，
        // 宁可报错也不要把两行悄悄并成一句断言。
        if !self.at_new_line() && matches!(self.kind(), TokenKind::Ident(n) if n == "has") {
            self.bump();
            let (segs, tspan) = self.parse_path_segs("`has` 的 trait 名")?;
            let span = lhs.span.to(tspan);
            lhs = Expr::new(
                ExprKind::Has {
                    expr: Box::new(lhs),
                    trait_name: segs.join("::"),
                },
                span,
            );
        }

        // 移位在表达式层自己认（`<<` / `>>` 没有词法 token），这里先让位：
        // 看见 `a << b` 时 `<<` 属于下一层，不是"小于"
        if self.shift_ahead().is_some() {
            return Some(lhs);
        }
        let op = match self.kind() {
            TokenKind::Punct(P::EqEq) => BinOp::Eq,
            TokenKind::Punct(P::Ne) => BinOp::Ne,
            TokenKind::Punct(P::Lt) => BinOp::Lt,
            TokenKind::Punct(P::Le) => BinOp::Le,
            TokenKind::Punct(P::Gt) => BinOp::Gt,
            TokenKind::Punct(P::Ge) => BinOp::Ge,
            _ => return Some(lhs),
        };
        self.bump();
        let rhs = self.parse_bitor()?;
        let span = lhs.span.to(rhs.span);
        let out = Expr::new(
            ExprKind::Binary {
                op,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
            },
            span,
        );
        if matches!(
            self.kind(),
            TokenKind::Punct(P::EqEq | P::Ne | P::Lt | P::Le | P::Gt | P::Ge)
        ) && self.shift_ahead().is_none()
        {
            let sp = self.span();
            self.err("比较不能链式书写：`a < b < c`，请加括号", sp);
        }
        Some(out)
    }

    /// `|` —— 优先级按 Rust 而不是 C（ADR-042）：`a & b == 0` 读成
    /// `(a & b) == 0`。C 的"位与比相等还松"是几十年的踩坑源，
    /// 这里不继承。
    fn parse_bitor(&mut self) -> Option<Expr> {
        let mut lhs = self.parse_bitxor()?;
        loop {
            if !self.at_punct(P::Pipe) || self.at_new_line() {
                return Some(lhs);
            }
            self.bump();
            let rhs = self.parse_bitxor()?;
            let span = lhs.span.to(rhs.span);
            lhs = Expr::new(
                ExprKind::Binary {
                    op: BinOp::BitOr,
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                },
                span,
            );
        }
    }

    fn parse_bitxor(&mut self) -> Option<Expr> {
        let mut lhs = self.parse_bitand()?;
        loop {
            if !self.at_punct(P::Caret) || self.at_new_line() {
                return Some(lhs);
            }
            self.bump();
            let rhs = self.parse_bitand()?;
            let span = lhs.span.to(rhs.span);
            lhs = Expr::new(
                ExprKind::Binary {
                    op: BinOp::BitXor,
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                },
                span,
            );
        }
    }

    fn parse_bitand(&mut self) -> Option<Expr> {
        let mut lhs = self.parse_shift()?;
        loop {
            if !self.at_punct(P::Amp) || self.at_new_line() {
                return Some(lhs);
            }
            self.bump();
            let rhs = self.parse_shift()?;
            let span = lhs.span.to(rhs.span);
            lhs = Expr::new(
                ExprKind::Binary {
                    op: BinOp::BitAnd,
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                },
                span,
            );
        }
    }

    /// `<<` / `>>` 是**两个相邻的 `<` / `>`**，不是独立 token。
    ///
    /// 理由：类型里的 `array<array<int>>` 会把 `>>` 读成两个 `>`。若让词法器
    /// 贪心吐一个 `Shr`，类型解析就得在"少了一半"的状态里往下走（要么回填、
    /// 要么拆 token），而类型解析是纯递归下降、没有回退点。放在表达式层认，
    /// 类型层根本不会走到这里，`<` / `>` 的含义在两边各归各的（ADR-042）。
    ///
    /// 代价是 `a < < b` 不算移位（本来也没人这么写），必须在同一行且紧挨着。
    fn shift_ahead(&self) -> Option<BinOp> {
        let p = match self.kind() {
            TokenKind::Punct(p @ (P::Lt | P::Gt)) => *p,
            _ => return None,
        };
        if self.pos + 1 >= self.tokens.len() {
            return None;
        }
        let (a, b) = (self.tokens[self.pos].span, self.tokens[self.pos + 1].span);
        if b.start != a.end || b.line != a.line {
            return None;
        }
        match self.tokens[self.pos + 1].kind {
            TokenKind::Punct(q) if q == p => Some(if p == P::Lt { BinOp::Shl } else { BinOp::Shr }),
            _ => None,
        }
    }

    fn parse_shift(&mut self) -> Option<Expr> {
        let mut lhs = self.parse_add()?;
        loop {
            if self.at_new_line() {
                return Some(lhs);
            }
            let Some(op) = self.shift_ahead() else {
                return Some(lhs);
            };
            // 两个 token 一起吞掉
            self.bump();
            self.bump();
            let rhs = self.parse_add()?;
            let span = lhs.span.to(rhs.span);
            lhs = Expr::new(
                ExprKind::Binary {
                    op,
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                },
                span,
            );
        }
    }

    fn parse_add(&mut self) -> Option<Expr> {
        let mut lhs = self.parse_mul()?;
        loop {
            let op = match self.kind() {
                TokenKind::Punct(P::Plus) => BinOp::Add,
                TokenKind::Punct(P::Minus) => {
                    // 行首的 `-` 不接续上一行：它更可能是一个新语句的一元负号。
                    // 宁可报"缺 `;`"，也不要把两行悄悄并成 `a - 1`。
                    if self.at_new_line() {
                        return Some(lhs);
                    }
                    BinOp::Sub
                }
                _ => return Some(lhs),
            };
            self.bump();
            let rhs = self.parse_mul()?;
            let span = lhs.span.to(rhs.span);
            lhs = Expr::new(
                ExprKind::Binary {
                    op,
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                },
                span,
            );
        }
    }

    /// 当前 token 是否在上一 token 的下一行（即"行首"）。
    fn at_new_line(&self) -> bool {
        self.pos > 0 && self.span().line > self.tokens[self.pos - 1].span.line
    }

    /// `expr as T`（ADR-012）。优先级高于 `*` `/`，低于一元负号 ——
    /// 所以 `-1 as int` 读成 `(-1) as int`，符合直觉。
    fn parse_cast(&mut self) -> Option<Expr> {
        let mut e = self.parse_unary()?;
        while self.at_kw(Kw::As) {
            self.bump();
            let ty = self.parse_type()?;
            let span = e.span.to(ty.span);
            e = Expr::new(
                ExprKind::Cast {
                    expr: Box::new(e),
                    ty,
                },
                span,
            );
        }
        Some(e)
    }

    fn parse_mul(&mut self) -> Option<Expr> {
        let mut lhs = self.parse_cast()?;
        loop {
            let op = match self.kind() {
                TokenKind::Punct(P::Star) => BinOp::Mul,
                TokenKind::Punct(P::Slash) => BinOp::Div,
                TokenKind::Punct(P::Percent) => BinOp::Rem,
                _ => return Some(lhs),
            };
            self.bump();
            let rhs = self.parse_cast()?;
            let span = lhs.span.to(rhs.span);
            lhs = Expr::new(
                ExprKind::Binary {
                    op,
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                },
                span,
            );
        }
    }

    fn parse_unary(&mut self) -> Option<Expr> {
        let start = self.span();
        // `await` 绑的是 primary（调用 / 下标 / 字段链）：既不吃二元运算符，
        // 也不吃 `-x`。与 Python 的 `await_primary: 'await' primary` 同一条规则（ADR-067）。
        if self.at_kw(Kw::Await) {
            self.bump();
            let inner = self.parse_postfix()?;
            let span = start.to(inner.span);
            return Some(Expr::new(ExprKind::Await(Box::new(inner)), span));
        }
        let op = match self.kind() {
            TokenKind::Punct(P::Minus) => UnOp::Neg,
            TokenKind::Punct(P::Bang) => UnOp::Not,
            _ => return self.parse_postfix(),
        };
        self.bump();
        let rhs = self.parse_unary()?;
        let span = start.to(rhs.span);
        Some(Expr::new(
            ExprKind::Unary {
                op,
                rhs: Box::new(rhs),
            },
            span,
        ))
    }

    fn parse_args(&mut self) -> Option<Vec<Expr>> {
        // 参数列表的括号同样解除 `if x {` 的 struct 字面量限制：
        // `if f(Point { x: 1 }) == p {`。与 `parse_paren` 的括号一致。
        let saved = self.no_struct;
        self.no_struct = false;
        let mut args = Vec::new();
        while !self.at_punct(P::RParen) && !self.at_eof() {
            let before = self.pos;
            if let Some(e) = self.parse_expr() {
                args.push(e);
            }
            if self.pos == before {
                self.bump();
            }
            if !self.eat_punct(P::Comma) {
                break;
            }
        }
        self.no_struct = saved;
        self.expect_punct(P::RParen, "参数列表结尾")?;
        Some(args)
    }

    fn parse_postfix(&mut self) -> Option<Expr> {
        let mut e = self.parse_primary()?;
        loop {
            match self.kind().clone() {
                TokenKind::Punct(P::LParen) => {
                    self.bump();
                    let args = self.parse_args()?;
                    let span = e.span.to(self.prev_span());
                    e = Expr::new(
                        ExprKind::Call {
                            callee: Box::new(e),
                            args,
                        },
                        span,
                    );
                }
                TokenKind::Punct(P::LBracket) => {
                    self.bump();
                    let index = self.parse_expr()?;
                    self.expect_punct(P::RBracket, "下标")?;
                    let span = e.span.to(self.prev_span());
                    e = Expr::new(
                        ExprKind::Index {
                            obj: Box::new(e),
                            index: Box::new(index),
                        },
                        span,
                    );
                }
                TokenKind::Punct(P::Dot) => {
                    self.bump();
                    let (name, name_span) = self.expect_ident("字段或方法名")?;
                    if self.at_punct(P::LParen) {
                        self.bump();
                        let args = self.parse_args()?;
                        let span = e.span.to(self.prev_span());
                        e = Expr::new(
                            ExprKind::MethodCall {
                                recv: Box::new(e),
                                name,
                                args,
                                name_span,
                            },
                            span,
                        );
                    } else {
                        let span = e.span.to(name_span);
                        e = Expr::new(
                            ExprKind::Field {
                                obj: Box::new(e),
                                name,
                                name_span,
                            },
                            span,
                        );
                    }
                }
                TokenKind::Punct(P::Question) => {
                    // `e?`：失败/为空提前返回（ADR-007）。
                    self.bump();
                    let span = e.span.to(self.prev_span());
                    e = Expr::new(ExprKind::Try(Box::new(e)), span);
                }
                _ => break,
            }
        }
        Some(e)
    }

    fn can_start_expr(&self) -> bool {
        match self.kind() {
            TokenKind::Ident(_)
            | TokenKind::Int(_)
            | TokenKind::Float(_)
            | TokenKind::Str(_) => true,
            TokenKind::Keyword(k) => matches!(
                k,
                Kw::True
                    | Kw::False
                    | Kw::NoneLit
                    | Kw::SelfValue
                    | Kw::If
                    | Kw::Match
                    | Kw::While
                    | Kw::Loop
                    | Kw::For
                    | Kw::Return
                    | Kw::Break
                    | Kw::Continue
                    // `await` 是前缀表达式：`return await f(x)` 里得能起头，
                    // 否则 `return` 会当成裸 `return;`，后面的 `await` 就成了
                    // 下一条语句的开头（ADR-067）。
                    | Kw::Await
            ),
            TokenKind::Punct(p) => matches!(
                p,
                P::LParen | P::LBracket | P::LBrace | P::Minus | P::Bang | P::Pipe | P::OrOr
            ),
            TokenKind::Eof => false,
        }
    }

    fn parse_primary(&mut self) -> Option<Expr> {
        let start = self.span();
        match self.kind().clone() {
            TokenKind::Int(v) => {
                self.bump();
                Some(Expr::new(ExprKind::Int(v), start))
            }
            TokenKind::Float(v) => {
                self.bump();
                Some(Expr::new(ExprKind::Float(v), start))
            }
            TokenKind::Str(s) => {
                self.bump();
                Some(self.build_string(s, start))
            }
            TokenKind::Keyword(k) => match k {
                Kw::True | Kw::False | Kw::NoneLit => {
                    self.bump();
                    let lit = k.as_literal().unwrap_or(Lit::None);
                    Some(Expr::new(ExprKind::Lit(lit), start))
                }
                Kw::SelfValue => {
                    self.bump();
                    Some(Expr::new(ExprKind::SelfValue, start))
                }
                Kw::If => self.parse_if(),
                Kw::While => self.parse_while(),
                Kw::Loop => self.parse_loop(),
                Kw::For => self.parse_for(),
                Kw::Match => self.parse_match(),
                Kw::Return => {
                    self.bump();
                    let value = if self.can_start_expr() {
                        self.parse_expr().map(Box::new)
                    } else {
                        None
                    };
                    Some(Expr::new(ExprKind::Return(value), start.to(self.prev_span())))
                }
                Kw::Break => {
                    self.bump();
                    let value = if self.can_start_expr() {
                        self.parse_expr().map(Box::new)
                    } else {
                        None
                    };
                    Some(Expr::new(ExprKind::Break(value), start.to(self.prev_span())))
                }
                Kw::Continue => {
                    self.bump();
                    Some(Expr::new(ExprKind::Continue, start))
                }
                Kw::Async => {
                    let sp = self.bump().span;
                    self.err("`async` 是保留关键字，v2 才实现", sp);
                    None
                }
                Kw::Await => {
                    let sp = self.bump().span;
                    self.err("`await` 后面要跟一个表达式：写 `await f(x)`", sp);
                    None
                }
                Kw::Macro => {
                    let sp = self.bump().span;
                    self.err("`macro` 是保留关键字，v1 不实现宏（见设计文档 §2.5）", sp);
                    None
                }
                other => {
                    let sp = self.span();
                    self.err(format!("期望表达式，实际是 `{}`", other.as_str()), sp);
                    None
                }
            },
            TokenKind::Ident(_) => {
                if self.looks_like_struct_lit() {
                    self.parse_struct_lit()
                } else {
                    // 限定名也是路径：`Player::new(...)`、`math::add(1, 2)`。
                    // 只吃 `::ident`，不吃 `.` —— `p.name` 的后缀留给字段访问。
                    let (first, s0) = self.expect_ident("标识符")?;
                    let mut segs = vec![first];
                    let mut sp = s0;
                    while self.at_punct(P::PathSep)
                        && matches!(self.nth_kind(1), TokenKind::Ident(_))
                    {
                        self.bump();
                        let (seg, s) = self.expect_ident("标识符")?;
                        segs.push(seg);
                        sp = sp.to(s);
                    }
                    Some(Expr::new(
                        ExprKind::Path(Path {
                            segments: segs,
                            span: sp,
                        }),
                        sp,
                    ))
                }
            }
            TokenKind::Punct(P::LParen) => {
                self.bump();
                // 括号解除 `if x {` 的 struct 字面量限制：`if (Point { x: 1 }).x`
                let saved = self.no_struct;
                self.no_struct = false;
                let inner = self.parse_expr();
                self.no_struct = saved;
                let inner = inner?;
                self.expect_punct(P::RParen, "括号")?;
                let span = start.to(self.prev_span());
                // 保留 span，不改写节点类型
                Some(Expr::new(inner.kind, span))
            }
            TokenKind::Punct(P::LBracket) => {
                self.bump();
                let mut items = Vec::new();
                while !self.at_punct(P::RBracket) && !self.at_eof() {
                    let before = self.pos;
                    if let Some(e) = self.parse_expr() {
                        items.push(e);
                    }
                    if self.pos == before {
                        self.bump();
                    }
                    if !self.eat_punct(P::Comma) {
                        break;
                    }
                }
                self.expect_punct(P::RBracket, "数组")?;
                let span = start.to(self.prev_span());
                Some(Expr::new(ExprKind::Array(items), span))
            }
            TokenKind::Punct(P::LBrace) => {
                let b = self.parse_block()?;
                Some(Expr::new(ExprKind::Block(b), start.to(self.prev_span())))
            }
            TokenKind::Punct(P::Hash) => {
                // `#{ k: v, ... }`。`#` 只服务这一处，不引入别的 `#` 语法。
                self.bump();
                if !self.at_punct(P::LBrace) {
                    self.err(
                        "`#` 后面必须是 `{`：字典字面量的写法是 `#{ k: v }`",
                        self.prev_span(),
                    );
                    return None;
                }
                self.bump();
                let mut pairs = Vec::new();
                while !self.at_punct(P::RBrace) && !self.at_eof() {
                    let before = self.pos;
                    let Some(k) = self.parse_expr() else { break };
                    if !self.eat_punct(P::Colon) {
                        self.err("字典字面量需要 `键: 值`", self.prev_span());
                        break;
                    }
                    let Some(v) = self.parse_expr() else { break };
                    pairs.push((k, v));
                    if self.pos == before {
                        self.bump();
                    }
                    if !self.eat_punct(P::Comma) {
                        break;
                    }
                }
                self.expect_punct(P::RBrace, "字典")?;
                let span = start.to(self.prev_span());
                Some(Expr::new(ExprKind::Dict(pairs), span))
            }
            TokenKind::Punct(P::Pipe) => self.parse_closure(),
            TokenKind::Punct(P::OrOr) => {
                // `|| expr` 空参数匿名函数
                self.bump();
                let body = self.parse_expr()?;
                Some(Expr::new(
                    ExprKind::Closure {
                        params: Vec::new(),
                        body: Box::new(body),
                    },
                    start.to(self.prev_span()),
                ))
            }
            other => {
                let sp = self.span();
                self.err(format!("期望表达式，实际是 {}", other.describe()), sp);
                None
            }
        }
    }

    fn parse_closure(&mut self) -> Option<Expr> {
        let start = self.bump().span; // |
        let mut params = Vec::new();
        while !self.at_punct(P::Pipe) && !self.at_eof() {
            let before = self.pos;
            if let Some(p) = self.parse_param() {
                params.push(p);
            }
            if self.pos == before {
                self.bump();
            }
            if !self.eat_punct(P::Comma) {
                break;
            }
        }
        self.expect_punct(P::Pipe, "匿名函数参数结尾")?;
        let body = self.parse_expr()?;
        Some(Expr::new(
            ExprKind::Closure {
                params,
                body: Box::new(body),
            },
            start.to(self.prev_span()),
        ))
    }

    /// `Name { field: expr, .. }` 的前瞻判定：`ident (. ident | :: ident)* {`
    ///
    /// `::` 是模块路径（`geo::Point { .. }`），`.` 是历史写法，两者都认。
    fn looks_like_struct_lit(&self) -> bool {
        if self.no_struct {
            return false;
        }
        if !matches!(self.kind(), TokenKind::Ident(_)) {
            return false;
        }
        let mut i = 1;
        loop {
            match self.nth_kind(i) {
                TokenKind::Punct(P::Dot) | TokenKind::Punct(P::PathSep) => {
                    match self.nth_kind(i + 1) {
                        TokenKind::Ident(_) => i += 2,
                        _ => return false,
                    }
                }
                TokenKind::Punct(P::LBrace) => return true,
                _ => return false,
            }
        }
    }

    fn parse_struct_lit(&mut self) -> Option<Expr> {
        let start = self.span();
        let mut segments = Vec::new();
        let (first, _) = self.expect_ident("类型名")?;
        segments.push(first);
        while matches!(self.kind(), TokenKind::Punct(P::Dot) | TokenKind::Punct(P::PathSep))
            && matches!(self.nth_kind(1), TokenKind::Ident(_))
        {
            self.bump();
            let (seg, _) = self.expect_ident("类型名")?;
            segments.push(seg);
        }
        let path_span = start.to(self.prev_span());
        self.expect_punct(P::LBrace, "结构体字面量")?;

        let saved = self.no_struct;
        self.no_struct = false;
        let mut fields = Vec::new();
        while !self.at_punct(P::RBrace) && !self.at_eof() {
            let before = self.pos;
            let (name, ns) = match self.expect_ident("字段名") {
                Some(v) => v,
                None => {
                    self.bump();
                    self.skip_to(&[P::Comma, P::RBrace]);
                    self.eat_punct(P::Comma);
                    continue;
                }
            };
            let value = if self.eat_punct(P::Colon) {
                match self.parse_expr() {
                    Some(v) => v,
                    None => {
                        self.skip_to(&[P::Comma, P::RBrace]);
                        self.eat_punct(P::Comma);
                        continue;
                    }
                }
            } else {
                // 简写 `Point { x, y }`
                Expr::new(
                    ExprKind::Path(Path {
                        segments: vec![name.clone()],
                        span: ns,
                    }),
                    ns,
                )
            };
            fields.push(FieldInit {
                name,
                value,
                span: ns.to(self.prev_span()),
            });
            if self.pos == before {
                self.bump();
            }
            if !self.eat_punct(P::Comma) {
                break;
            }
        }
        self.no_struct = saved;
        self.expect_punct(P::RBrace, "结构体字面量")?;

        Some(Expr::new(
            ExprKind::StructLit {
                path: Path {
                    segments,
                    span: path_span,
                },
                fields,
            },
            start.to(self.prev_span()),
        ))
    }

    fn parse_if(&mut self) -> Option<Expr> {
        let start = self.bump().span; // if
        let saved = self.no_struct;
        self.no_struct = true;
        let cond = self.parse_expr();
        self.no_struct = saved;
        let cond = cond?;
        let then = self.parse_block()?;

        let else_ = if self.eat_kw(Kw::Else) {
            if self.at_kw(Kw::If) {
                Some(Box::new(self.parse_if()?))
            } else {
                let sp = self.span();
                let b = self.parse_block()?;
                Some(Box::new(Expr::new(ExprKind::Block(b), sp.to(self.prev_span()))))
            }
        } else {
            None
        };

        Some(Expr::new(
            ExprKind::If {
                cond: Box::new(cond),
                then,
                else_,
            },
            start.to(self.prev_span()),
        ))
    }

    fn parse_while(&mut self) -> Option<Expr> {
        let start = self.bump().span;
        let saved = self.no_struct;
        self.no_struct = true;
        let cond = self.parse_expr();
        self.no_struct = saved;
        let cond = cond?;
        let body = self.parse_block()?;
        Some(Expr::new(
            ExprKind::While {
                cond: Box::new(cond),
                body,
            },
            start.to(self.prev_span()),
        ))
    }

    fn parse_loop(&mut self) -> Option<Expr> {
        let start = self.bump().span;
        let body = self.parse_block()?;
        Some(Expr::new(
            ExprKind::Loop { body },
            start.to(self.prev_span()),
        ))
    }

    fn parse_for(&mut self) -> Option<Expr> {
        let start = self.bump().span;
        let (bind, _) = self.expect_ident("迭代变量")?;
        if !self.eat_kw(Kw::In) {
            let sp = self.span();
            self.err("`for` 需要 `in`：`for x in iter`", sp);
            return None;
        }
        let saved = self.no_struct;
        self.no_struct = true;
        let iter = self.parse_expr();
        self.no_struct = saved;
        let iter = iter?;
        let body = self.parse_block()?;
        Some(Expr::new(
            ExprKind::For {
                bind,
                iter: Box::new(iter),
                body,
            },
            start.to(self.prev_span()),
        ))
    }

    fn parse_match(&mut self) -> Option<Expr> {
        let start = self.bump().span;
        let saved = self.no_struct;
        self.no_struct = true;
        let scrutinee = self.parse_expr();
        self.no_struct = saved;
        let scrutinee = scrutinee?;

        self.expect_punct(P::LBrace, "match 体")?;
        let mut arms = Vec::new();
        while !self.at_punct(P::RBrace) && !self.at_eof() {
            let before = self.pos;
            let pat = match self.parse_pattern() {
                Some(p) => p,
                None => {
                    self.bump();
                    self.skip_to(&[P::Comma, P::RBrace]);
                    self.eat_punct(P::Comma);
                    continue;
                }
            };
            let arm_start = pat.span;
            let guard = if self.at_kw(Kw::If) {
                self.bump();
                self.parse_expr()
            } else {
                None
            };
            if !self.eat_punct(P::FatArrow) {
                let sp = self.span();
                self.err("match 分支需要 `=>`", sp);
                self.skip_to(&[P::Comma, P::RBrace]);
                self.eat_punct(P::Comma);
                continue;
            }
            let body = match self.parse_expr() {
                Some(b) => b,
                None => {
                    self.skip_to(&[P::Comma, P::RBrace]);
                    self.eat_punct(P::Comma);
                    continue;
                }
            };
            arms.push(MatchArm {
                pattern: pat,
                guard,
                body,
                span: arm_start.to(self.prev_span()),
            });
            if self.pos == before {
                self.bump();
            }
            self.eat_punct(P::Comma);
        }
        self.expect_punct(P::RBrace, "match 体")?;

        Some(Expr::new(
            ExprKind::Match {
                scrutinee: Box::new(scrutinee),
                arms,
            },
            start.to(self.prev_span()),
        ))
    }

    /// 一个模式，可能是 `A | B | C`（ADR-010）。
    /// 模式位置上直接当类型用的内建标量名（ADR-027）。
    ///
    /// `array`/`dict`/`object`/`function` 不做模式：元素类型未知，匹配了也没法收窄。
    fn is_scalar_type_name(name: &str) -> bool {
        matches!(name, "int" | "float" | "string" | "bool" | "number")
    }

    fn parse_pattern(&mut self) -> Option<Pattern> {
        let first = self.parse_pattern_one()?;
        if !self.at_punct(P::Pipe) {
            return Some(first);
        }
        let start = first.span;
        let mut alts = vec![first];
        while self.eat_punct(P::Pipe) {
            match self.parse_pattern_one() {
                Some(p) => alts.push(p),
                None => break,
            }
        }
        Some(Pattern {
            kind: PatternKind::Or(alts),
            span: start.to(self.prev_span()),
        })
    }

    fn parse_pattern_one(&mut self) -> Option<Pattern> {
        let span = self.span();
        match self.kind().clone() {
            // `dyn Shape => ...`：能力模式（ADR-027）
            TokenKind::Keyword(Kw::Dyn) => {
                self.bump();
                let (segs, ns) = self.parse_path_segs("trait 名")?;
                let end = span.to(ns);
                Some(Pattern {
                    kind: PatternKind::Type(TypeRef {
                        name: segs.join("::"),
                        nullable: false,
                        is_dyn: true,
                        args: Vec::new(),
                        fn_sig: None,
                        span: end,
                    }),
                    span: end,
                })
            }
            TokenKind::Ident(name) if name == "_" => {
                self.bump();
                Some(Pattern {
                    kind: PatternKind::Wild,
                    span,
                })
            }
            TokenKind::Int(v) => {
                self.bump();
                Some(Pattern {
                    kind: PatternKind::Int(v),
                    span,
                })
            }
            TokenKind::Float(v) => {
                self.bump();
                Some(Pattern {
                    kind: PatternKind::Float(v),
                    span,
                })
            }
            TokenKind::Str(s) => {
                self.bump();
                Some(Pattern {
                    kind: PatternKind::Str(s),
                    span,
                })
            }
            TokenKind::Keyword(k) => match k.as_literal() {
                Some(lit) => {
                    self.bump();
                    Some(Pattern {
                        kind: PatternKind::Lit(lit),
                        span,
                    })
                }
                None => {
                    let d = k.as_str();
                    self.err(format!("`{d}` 不能作为 match 模式"), span);
                    None
                }
            },
            TokenKind::Ident(name) => {
                self.bump();
                let mut segments = vec![name];
                let mut end = span;
                // 模式路径的分隔符：`::` 是正牌（`Msg::Quit`），`.` 是早期
                // 写法（`Msg.Quit`），两个都认 —— 不认 `::` 的话 `Msg::Quit`
                // 会停在 `Msg`，然后卡在 `::` 上报"分支需要 =>"
                while (self.at_punct(P::PathSep) || self.at_punct(P::Dot))
                    && matches!(self.nth_kind(1), TokenKind::Ident(_))
                {
                    self.bump();
                    let (seg, sp) = self.expect_ident("模式路径")?;
                    segments.push(seg);
                    end = sp;
                }
                let path = Path {
                    segments,
                    span: span.to(end),
                };
                // `Point { x, y }`：路径后紧跟 `{` 就是 struct 解构
                if self.at_punct(P::LBrace) {
                    return self.parse_struct_pattern(path, span);
                }
                // 大写开头视为类型常量 / 变体，小写视为绑定
                let is_variant = path
                    .segments
                    .first()
                    .and_then(|s| s.chars().next())
                    .is_some_and(|c| c.is_uppercase());
                let single = path.segments.len() == 1;
                // `Msg::Move(a, b)`：enum 元组变体解构。
                //
                // 单段小写 `f(x)` 不是模式 —— 报清楚，比让它落到"绑定 f
                // 然后 `(x)` 无处安放"好。
                if self.at_punct(P::LParen) {
                    if single && !is_variant {
                        let d = path.last().to_string();
                        self.err(
                            format!("模式里不能写函数调用；`{d}(...)` 只用于 enum 变体解构"),
                            self.span(),
                        );
                        return None;
                    }
                    return self.parse_variant_pattern(path, span);
                }
                let kind = if !single || is_variant {
                    // 大写 / 多段：交给分析层判定是"类型模式"还是"没有枚举"。
                    // parser 没有符号表，不知道 `Sq` 是 struct 还是 enum 常量。
                    PatternKind::Path(path)
                } else {
                    let name = path.segments.into_iter().next().unwrap_or_default();
                    if Self::is_scalar_type_name(&name) {
                        // `int` / `string` 在模式位置是类型，不是绑定 ——
                        // 没人会拿这些名字当变量（ADR-027）
                        PatternKind::Type(TypeRef {
                            name,
                            nullable: false,
                            is_dyn: false,
                            args: Vec::new(),
                            fn_sig: None,
                            span: span.to(end),
                        })
                    } else {
                        PatternKind::Binding(name)
                    }
                };
                Some(Pattern { kind, span: span.to(end) })
            }
            other => {
                let d = other.describe();
                self.err(format!("期望 match 模式，实际是 {d}"), span);
                None
            }
        }
    }

    /// `{ x, y: inner, .. }` —— 调用时 `{` 还没吃。
    fn parse_struct_pattern(&mut self, path: Path, start: Span) -> Option<Pattern> {
        self.bump(); // `{`
        let mut fields = Vec::new();
        let mut rest = false;
        while !self.at_punct(P::RBrace) && !self.at_eof() {
            if self.at_punct(P::DotDot) {
                self.bump();
                rest = true;
                self.eat_punct(P::Comma);
                break;
            }
            let fspan = self.span();
            let (name, _) = self.expect_ident("字段名")?;
            let pat = if self.eat_punct(P::Colon) {
                self.parse_pattern()
            } else {
                None
            };
            fields.push(FieldPat {
                name,
                pat,
                span: fspan.to(self.prev_span()),
            });
            if !self.eat_punct(P::Comma) {
                break;
            }
        }
        self.expect_punct(P::RBrace, "struct 模式")?;
        Some(Pattern {
            kind: PatternKind::Struct { path, fields, rest },
            span: start.to(self.prev_span()),
        })
    }

    /// `(a, b)` —— 调用时 `(` 还没吃。
    fn parse_variant_pattern(&mut self, path: Path, start: Span) -> Option<Pattern> {
        self.bump(); // `(`
        let mut items = Vec::new();
        while !self.at_punct(P::RParen) && !self.at_eof() {
            let p = self.parse_pattern()?;
            items.push(p);
            if !self.eat_punct(P::Comma) {
                break;
            }
        }
        self.expect_punct(P::RParen, "变体模式")?;
        Some(Pattern {
            kind: PatternKind::Variant { path, items },
            span: start.to(self.prev_span()),
        })
    }

    fn build_string(&mut self, lit: StrLit, span: Span) -> Expr {
        if let Some(text) = lit.as_text() {
            return Expr::new(
                ExprKind::Str(StrLit {
                    parts: vec![StrPart::Text(text.to_string())],
                }),
                span,
            );
        }

        let mut pieces = Vec::new();
        for part in lit.parts {
            match part {
                StrPart::Text(t) => pieces.push(StrPiece::Text(t)),
                StrPart::Expr(src, sp) => {
                    let (tokens, bag) = Lexer::tokenize(&src);
                    self.bag.extend(bag.into_items());
                    let mut sub = Parser::new(&tokens);
                    match sub.parse_expr() {
                        Some(e) => {
                            if !matches!(sub.kind(), TokenKind::Eof) {
                                let extra = sub.span();
                                sub.err("插值表达式后有多余内容", extra);
                            }
                            self.bag.extend(sub.bag.into_items());
                            pieces.push(StrPiece::Expr(e));
                        }
                        None => {
                            self.bag.extend(sub.bag.into_items());
                            self.bag
                                .push(Diagnostic::warning("插值表达式解析失败", sp));
                        }
                    }
                }
            }
        }
        Expr::new(ExprKind::Interp(pieces), span)
    }
}

/// 块状表达式：自带语句边界，后面不强制 `;`。
fn is_block_like(e: &Expr) -> bool {
    matches!(
        &e.kind,
        ExprKind::If { .. }
            | ExprKind::While { .. }
            | ExprKind::Loop { .. }
            | ExprKind::For { .. }
            | ExprKind::Match { .. }
            | ExprKind::Block(_)
    )
}
