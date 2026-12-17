//! 词法。
//!
//! 三条约定：
//! 1. `None` / `true` / `false` 是**关键字**，不是标识符（避免用户用它们当变量名后语义漂移）。
//! 2. `...` / `macro` / `async` / `await` 是**保留字**：这里正常出 token，parser 报"未实现"。
//! 3. 字符串插值 `"{self.r}"` 在词法层切成片段，表达式源码留给 parser 递归解析。

use rua_core::Span;

use crate::diagnostic::{Diagnostic, DiagnosticBag};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Keyword {
    Fn,
    Let,
    If,
    Else,
    While,
    Loop,
    For,
    In,
    Break,
    Continue,
    Return,
    Struct,
    Enum,
    Match,
    Trait,
    Impl,
    Use,
    /// `self`：方法内的接收者。
    SelfValue,
    True,
    False,
    /// `None`：单例值，大写（与 Python 一致，和类型名 `None` 同形）。
    NoneLit,
    /// 保留：v2 异步。
    Async,
    /// 保留：v2 异步。
    Await,
    /// 保留：宏（见设计文档 §2.5）。
    Macro,
    /// `pub`：跨模块可见性。默认私有（见设计文档 §6.6）。
    Pub,
    /// `mod`：内联命名空间。**只支持 `mod a { ... }`**，不支持 `mod a;` ——
    /// Rua 的模块是"文件存在即是模块"，不需要声明，见 ADR-011。
    Mod,
    /// `as`：运行期类型断言（`x as Point`），不是转换。
    As,
    /// `type`：编译期类型别名（`type Cells = array<array<int>>;`）。
    ///
    /// **纯编译期**：别名在分析阶段展开成目标类型，运行期没有任何痕迹
    /// —— 没有新类型、没有新 descriptor、没有新指令，见 ADR-014。
    Type,
    /// `dyn`：trait 当类型用（`s: dyn Shape` / `match v { dyn Shape => ... }`）。
    ///
    /// 裸写 trait 名报错 —— `Shape` 和 `Sq` 在类型位置长得一样，
    /// 必须区分"接口约束"和"具体类型"（ADR-027）。
    Dyn,
    /// `const`：编译期常量（`const MAX_HP: int = 100;`）。
    ///
    /// 只做只读、无运行期状态的编译期常量；没有可变全局 `static`。
    Const,
}

impl Keyword {
    pub fn lookup(s: &str) -> Option<Self> {
        Some(match s {
            "fn" => Self::Fn,
            "let" => Self::Let,
            "if" => Self::If,
            "else" => Self::Else,
            "while" => Self::While,
            "loop" => Self::Loop,
            "for" => Self::For,
            "in" => Self::In,
            "break" => Self::Break,
            "continue" => Self::Continue,
            "return" => Self::Return,
            "struct" => Self::Struct,
            "enum" => Self::Enum,
            "match" => Self::Match,
            "trait" => Self::Trait,
            "impl" => Self::Impl,
            "use" => Self::Use,
            "self" => Self::SelfValue,
            "true" => Self::True,
            "false" => Self::False,
            "None" => Self::NoneLit,
            "async" => Self::Async,
            "await" => Self::Await,
            "macro" => Self::Macro,
            "pub" => Self::Pub,
            "mod" => Self::Mod,
            "as" => Self::As,
            "type" => Self::Type,
            "dyn" => Self::Dyn,
            "const" => Self::Const,
            _ => return None,
        })
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fn => "fn",
            Self::Let => "let",
            Self::If => "if",
            Self::Else => "else",
            Self::While => "while",
            Self::Loop => "loop",
            Self::For => "for",
            Self::In => "in",
            Self::Break => "break",
            Self::Continue => "continue",
            Self::Return => "return",
            Self::Struct => "struct",
            Self::Enum => "enum",
            Self::Match => "match",
            Self::Trait => "trait",
            Self::Impl => "impl",
            Self::Use => "use",
            Self::SelfValue => "self",
            Self::True => "true",
            Self::False => "false",
            Self::NoneLit => "None",
            Self::Async => "async",
            Self::Await => "await",
            Self::Macro => "macro",
            Self::Pub => "pub",
            Self::Mod => "mod",
            Self::As => "as",
            Self::Type => "type",
            Self::Dyn => "dyn",
            Self::Const => "const",
        }
    }

    /// 能否作为值的字面量。
    pub const fn as_literal(self) -> Option<Lit> {
        match self {
            Self::True => Some(Lit::Bool(true)),
            Self::False => Some(Lit::Bool(false)),
            Self::NoneLit => Some(Lit::None),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Punct {
    LParen,
    RParen,
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    Comma,
    Semi,
    Dot,
    /// `..`
    DotDot,
    /// `..=`
    DotDotEq,
    Colon,
    /// `::`
    PathSep,
    /// `->`
    Arrow,
    /// `=>`
    FatArrow,
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    Eq,
    EqEq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    AndAnd,
    OrOr,
    Bang,
    Question,
    Pipe,
    /// `&` —— 位与（ADR-042）。
    Amp,
    /// `^` —— 位异或（ADR-042）。
    Caret,
    /// `#` —— 只用于字典字面量 `#{ k: v }`。
    Hash,
    PlusEq,
    MinusEq,
    StarEq,
    SlashEq,
    PercentEq,
    /// `&=` / `|=` / `^=` / `<<=` / `>>=` —— 位运算的复合赋值（ADR-042）。
    AmpEq,
    PipeEq,
    CaretEq,
    ShlEq,
    ShrEq,
}

impl Punct {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LParen => "(",
            Self::RParen => ")",
            Self::LBrace => "{",
            Self::RBrace => "}",
            Self::LBracket => "[",
            Self::RBracket => "]",
            Self::Comma => ",",
            Self::Semi => ";",
            Self::Dot => ".",
            Self::DotDot => "..",
            Self::DotDotEq => "..=",
            Self::Colon => ":",
            Self::PathSep => "::",
            Self::Arrow => "->",
            Self::FatArrow => "=>",
            Self::Plus => "+",
            Self::Minus => "-",
            Self::Star => "*",
            Self::Slash => "/",
            Self::Percent => "%",
            Self::Eq => "=",
            Self::EqEq => "==",
            Self::Ne => "!=",
            Self::Lt => "<",
            Self::Le => "<=",
            Self::Gt => ">",
            Self::Ge => ">=",
            Self::AndAnd => "&&",
            Self::OrOr => "||",
            Self::Bang => "!",
            Self::Question => "?",
            Self::Pipe => "|",
            Self::Amp => "&",
            Self::Caret => "^",
            Self::Hash => "#",
            Self::PlusEq => "+=",
            Self::MinusEq => "-=",
            Self::StarEq => "*=",
            Self::SlashEq => "/=",
            Self::PercentEq => "%=",
            Self::AmpEq => "&=",
            Self::PipeEq => "|=",
            Self::CaretEq => "^=",
            Self::ShlEq => "<<=",
            Self::ShrEq => ">>=",
        }
    }
}

/// 词法层的字面量。`bool` / `None` 由关键字折叠而来。
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Lit {
    Bool(bool),
    None,
}

/// 字符串片段。插值片段的表达式源码由 parser 递归解析。
#[derive(Clone, Debug, PartialEq)]
pub enum StrPart {
    Text(String),
    /// `(表达式源码, 源码位置)`
    Expr(String, Span),
}

#[derive(Clone, Debug, PartialEq)]
pub struct StrLit {
    pub parts: Vec<StrPart>,
}

impl StrLit {
    /// 纯文本（无插值）时返回内容。
    pub fn as_text(&self) -> Option<&str> {
        match self.parts.as_slice() {
            [StrPart::Text(s)] => Some(s),
            [] => Some(""),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum TokenKind {
    Eof,
    Ident(String),
    Keyword(Keyword),
    Int(i64),
    Float(f64),
    Str(StrLit),
    Punct(Punct),
}

impl TokenKind {
    /// 诊断信息里怎么称呼它。
    pub fn describe(&self) -> String {
        match self {
            Self::Eof => "end of file".to_string(),
            Self::Ident(s) => format!("identifier `{s}`"),
            Self::Keyword(k) => format!("keyword `{}`", k.as_str()),
            Self::Int(v) => format!("integer `{v}`"),
            Self::Float(v) => format!("float `{v}`"),
            Self::Str(_) => "string".to_string(),
            Self::Punct(p) => format!("`{}`", p.as_str()),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Token {
    pub kind: TokenKind,
    pub span: Span,
}

/// 词法分析器。
///
/// 出错**不中断**：跳过无法识别的字符、继续产 token，错误全部进 `DiagnosticBag`。
/// 这样一次编译能报出所有词法错误，而不是改一个跑一次。
pub struct Lexer<'a> {
    src: &'a str,
    pos: usize,
    line: u32,
    col: u32,
}

impl<'a> Lexer<'a> {
    pub fn new(src: &'a str) -> Self {
        Self {
            src,
            pos: 0,
            line: 1,
            col: 1,
        }
    }

    /// 一次性切成 token 列表（末尾一定有一个 `Eof`）。
    pub fn tokenize(src: &str) -> (Vec<Token>, DiagnosticBag) {
        let mut lx = Lexer::new(src);
        let mut out = Vec::new();
        let mut bag = DiagnosticBag::new();
        loop {
            let tok = lx.next_token(&mut bag);
            let done = matches!(tok.kind, TokenKind::Eof);
            out.push(tok);
            if done {
                break;
            }
        }
        (out, bag)
    }

    fn peek(&self) -> Option<char> {
        self.src[self.pos..].chars().next()
    }

    fn peek_at(&self, n: usize) -> Option<char> {
        self.src[self.pos..].chars().nth(n)
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += c.len_utf8();
        if c == '\n' {
            self.line += 1;
            self.col = 1;
        } else {
            self.col += 1;
        }
        Some(c)
    }

    fn mark(&self) -> (usize, u32, u32) {
        (self.pos, self.line, self.col)
    }

    fn span(&self, start: (usize, u32, u32)) -> Span {
        Span::new(start.0 as u32, self.pos as u32, start.1, start.2)
    }

    fn token(&self, kind: TokenKind, start: (usize, u32, u32)) -> Token {
        Token {
            kind,
            span: self.span(start),
        }
    }

    fn next_token(&mut self, bag: &mut DiagnosticBag) -> Token {
        self.skip_trivia(bag);
        let start = self.mark();

        let Some(c) = self.peek() else {
            return self.token(TokenKind::Eof, start);
        };

        if is_ident_start(c) {
            return self.ident_or_keyword(start);
        }
        if c.is_ascii_digit() {
            return self.number(start, bag);
        }
        if c == '"' {
            return self.string(start, bag);
        }
        self.punct(start, bag)
    }

    fn skip_trivia(&mut self, bag: &mut DiagnosticBag) {
        loop {
            match self.peek() {
                Some(c) if c.is_whitespace() => {
                    self.bump();
                }
                Some('/') if self.peek_at(1) == Some('/') => {
                    while let Some(c) = self.peek() {
                        if c == '\n' {
                            break;
                        }
                        self.bump();
                    }
                }
                Some('/') if self.peek_at(1) == Some('*') => {
                    let start = self.mark();
                    self.bump();
                    self.bump();
                    let mut depth = 1usize;
                    while depth > 0 {
                        match self.peek() {
                            None => {
                                bag.push(Diagnostic::error(
                                    "unterminated block comment",
                                    Span::new(start.0 as u32, self.pos as u32, start.1, start.2),
                                ));
                                break;
                            }
                            Some('*') if self.peek_at(1) == Some('/') => {
                                self.bump();
                                self.bump();
                                depth -= 1;
                            }
                            Some('/') if self.peek_at(1) == Some('*') => {
                                self.bump();
                                self.bump();
                                depth += 1;
                            }
                            Some(_) => {
                                self.bump();
                            }
                        }
                    }
                }
                _ => break,
            }
        }
    }

    fn ident_or_keyword(&mut self, start: (usize, u32, u32)) -> Token {
        let mut s = String::new();
        while let Some(c) = self.peek() {
            if is_ident_continue(c) {
                s.push(c);
                self.bump();
            } else {
                break;
            }
        }
        let kind = match Keyword::lookup(&s) {
            Some(k) => TokenKind::Keyword(k),
            None => TokenKind::Ident(s),
        };
        self.token(kind, start)
    }

    fn number(&mut self, start: (usize, u32, u32), bag: &mut DiagnosticBag) -> Token {
        let mut text = String::new();
        let mut is_float = false;

        // 0x / 0b / 0o
        if self.peek() == Some('0') {
            match self.peek_at(1) {
                Some('x' | 'X') => {
                    self.bump();
                    self.bump();
                    let mut digits = String::new();
                    while let Some(c) = self.peek() {
                        if c.is_ascii_hexdigit() || c == '_' {
                            if c != '_' {
                                digits.push(c);
                            }
                            self.bump();
                        } else {
                            break;
                        }
                    }
                    return match i64::from_str_radix(&digits, 16) {
                        Ok(v) if !digits.is_empty() => self.token(TokenKind::Int(v), start),
                        _ => {
                            bag.push(Diagnostic::error(
                                "invalid or out-of-range hex literal",
                                self.span(start),
                            ));
                            self.token(TokenKind::Int(0), start)
                        }
                    };
                }
                Some('b' | 'B') => {
                    self.bump();
                    self.bump();
                    let mut digits = String::new();
                    while let Some(c) = self.peek() {
                        if c == '0' || c == '1' || c == '_' {
                            if c != '_' {
                                digits.push(c);
                            }
                            self.bump();
                        } else {
                            break;
                        }
                    }
                    return match i64::from_str_radix(&digits, 2) {
                        Ok(v) if !digits.is_empty() => self.token(TokenKind::Int(v), start),
                        _ => {
                            bag.push(Diagnostic::error("invalid or out-of-range binary literal", self.span(start)));
                            self.token(TokenKind::Int(0), start)
                        }
                    };
                }
                _ => {}
            }
        }

        while let Some(c) = self.peek() {
            if c.is_ascii_digit() || c == '_' {
                if c != '_' {
                    text.push(c);
                }
                self.bump();
            } else {
                break;
            }
        }

        // `1.5` 是浮点；`1..5` 与 `1.method()` 不是。
        if self.peek() == Some('.') && self.peek_at(1).is_some_and(|c| c.is_ascii_digit()) {
            is_float = true;
            text.push('.');
            self.bump();
            while let Some(c) = self.peek() {
                if c.is_ascii_digit() || c == '_' {
                    if c != '_' {
                        text.push(c);
                    }
                    self.bump();
                } else {
                    break;
                }
            }
        }

        // 指数：`1e3` / `1.5e-2`
        if matches!(self.peek(), Some('e' | 'E')) {
            let next = self.peek_at(1);
            let exp_ok = next.is_some_and(|c| c.is_ascii_digit())
                || (matches!(next, Some('+' | '-'))
                    && self.peek_at(2).is_some_and(|c| c.is_ascii_digit()));
            if exp_ok {
                is_float = true;
                text.push('e');
                self.bump();
                if let Some(sign @ ('+' | '-')) = self.peek() {
                    text.push(sign);
                    self.bump();
                }
                while let Some(c) = self.peek() {
                    if c.is_ascii_digit() {
                        text.push(c);
                        self.bump();
                    } else {
                        break;
                    }
                }
            }
        }

        if is_float {
            match text.parse::<f64>() {
                Ok(v) => self.token(TokenKind::Float(v), start),
                Err(_) => {
                    bag.push(Diagnostic::error("invalid float literal", self.span(start)));
                    self.token(TokenKind::Float(0.0), start)
                }
            }
        } else {
            match text.parse::<i64>() {
                Ok(v) => self.token(TokenKind::Int(v), start),
                Err(_) => {
                    bag.push(Diagnostic::error("integer literal out of range", self.span(start)));
                    self.token(TokenKind::Int(0), start)
                }
            }
        }
    }

    fn string(&mut self, start: (usize, u32, u32), bag: &mut DiagnosticBag) -> Token {
        self.bump(); // the leading `"`
        let mut parts: Vec<StrPart> = Vec::new();
        let mut cur = String::new();

        loop {
            match self.peek() {
                None => {
                    bag.push(Diagnostic::error("unterminated string", self.span(start)));
                    break;
                }
                Some('"') => {
                    self.bump();
                    break;
                }
                Some('\\') => {
                    self.bump();
                    match self.bump() {
                        Some('n') => cur.push('\n'),
                        Some('t') => cur.push('\t'),
                        Some('r') => cur.push('\r'),
                        Some('0') => cur.push('\0'),
                        Some('\\') => cur.push('\\'),
                        Some('"') => cur.push('"'),
                        Some('\'') => cur.push('\''),
                        Some('{') => cur.push('{'),
                        Some('}') => cur.push('}'),
                        Some(other) => {
                            cur.push(other);
                            bag.push(Diagnostic::warning(
                                format!("unknown escape `\\{other}`, taken literally"),
                                self.span(start),
                            ));
                        }
                        None => {
                            bag.push(Diagnostic::error("unterminated string", self.span(start)));
                            break;
                        }
                    }
                }
                Some('{') => {
                    self.bump();
                    let e_start = self.mark();
                    let mut depth = 1usize;
                    let mut src = String::new();
                    while let Some(c) = self.peek() {
                        match c {
                            '{' => {
                                depth += 1;
                                src.push(c);
                                self.bump();
                            }
                            '}' => {
                                depth -= 1;
                                if depth == 0 {
                                    self.bump();
                                    break;
                                }
                                src.push(c);
                                self.bump();
                            }
                            '"' => {
                                // 插值里嵌套的字符串整段抄走，避免把里面的 `}` 当边界。
                                src.push('"');
                                self.bump();
                                while let Some(c2) = self.peek() {
                                    src.push(c2);
                                    self.bump();
                                    if c2 == '\\' {
                                        if let Some(c3) = self.peek() {
                                            src.push(c3);
                                            self.bump();
                                        }
                                    } else if c2 == '"' {
                                        break;
                                    }
                                }
                            }
                            '\n' => {
                                src.push('\n');
                                self.bump();
                            }
                            _ => {
                                src.push(c);
                                self.bump();
                            }
                        }
                    }
                    if depth != 0 {
                        bag.push(Diagnostic::error(
                            "missing `}` in string interpolation",
                            Span::new(e_start.0 as u32, self.pos as u32, e_start.1, e_start.2),
                        ));
                    }
                    if !cur.is_empty() {
                        parts.push(StrPart::Text(std::mem::take(&mut cur)));
                    }
                    parts.push(StrPart::Expr(
                        src,
                        Span::new(e_start.0 as u32, self.pos as u32, e_start.1, e_start.2),
                    ));
                }
                Some(c) => {
                    cur.push(c);
                    self.bump();
                }
            }
        }

        if !cur.is_empty() || parts.is_empty() {
            parts.push(StrPart::Text(cur));
        }
        self.token(TokenKind::Str(StrLit { parts }), start)
    }

    fn punct(&mut self, start: (usize, u32, u32), bag: &mut DiagnosticBag) -> Token {
        let c = self.peek().unwrap_or('\0');
        let c1 = self.peek_at(1);
        let c2 = self.peek_at(2);

        macro_rules! take {
            ($n:expr, $p:expr) => {{
                for _ in 0..$n {
                    self.bump();
                }
                return self.token(TokenKind::Punct($p), start);
            }};
        }

        match (c, c1, c2) {
            ('.', Some('.'), Some('=')) => take!(3, Punct::DotDotEq),
            ('.', Some('.'), _) => take!(2, Punct::DotDot),
            // `<<=` / `>>=` 先于 `<=` / `>=` 匹配：三个字符的规则必须排在两个字符之前
            ('<', Some('<'), Some('=')) => take!(3, Punct::ShlEq),
            ('>', Some('>'), Some('=')) => take!(3, Punct::ShrEq),
            ('-', Some('>'), _) => take!(2, Punct::Arrow),
            ('=', Some('='), _) => take!(2, Punct::EqEq),
            ('=', Some('>'), _) => take!(2, Punct::FatArrow),
            ('!', Some('='), _) => take!(2, Punct::Ne),
            ('<', Some('='), _) => take!(2, Punct::Le),
            ('>', Some('='), _) => take!(2, Punct::Ge),
            ('&', Some('&'), _) => take!(2, Punct::AndAnd),
            ('|', Some('|'), _) => take!(2, Punct::OrOr),
            ('+', Some('='), _) => take!(2, Punct::PlusEq),
            ('-', Some('='), _) => take!(2, Punct::MinusEq),
            ('*', Some('='), _) => take!(2, Punct::StarEq),
            ('/', Some('='), _) => take!(2, Punct::SlashEq),
            ('%', Some('='), _) => take!(2, Punct::PercentEq),
            ('&', Some('='), _) => take!(2, Punct::AmpEq),
            ('|', Some('='), _) => take!(2, Punct::PipeEq),
            ('^', Some('='), _) => take!(2, Punct::CaretEq),
            (':', Some(':'), _) => take!(2, Punct::PathSep),
            _ => {}
        }

        let p = match c {
            '(' => Punct::LParen,
            ')' => Punct::RParen,
            '{' => Punct::LBrace,
            '}' => Punct::RBrace,
            '[' => Punct::LBracket,
            ']' => Punct::RBracket,
            ',' => Punct::Comma,
            ';' => Punct::Semi,
            '.' => Punct::Dot,
            ':' => Punct::Colon,
            '+' => Punct::Plus,
            '-' => Punct::Minus,
            '*' => Punct::Star,
            '/' => Punct::Slash,
            '%' => Punct::Percent,
            '=' => Punct::Eq,
            '<' => Punct::Lt,
            '>' => Punct::Gt,
            '!' => Punct::Bang,
            '?' => Punct::Question,
            '|' => Punct::Pipe,
            '&' => Punct::Amp,
            '^' => Punct::Caret,
            '#' => Punct::Hash,
            _ => {
                self.bump();
                bag.push(Diagnostic::error(
                    format!("unrecognized character `{c}`"),
                    self.span(start),
                ));
                return self.next_token(bag);
            }
        };
        self.bump();
        self.token(TokenKind::Punct(p), start)
    }
}

fn is_ident_start(c: char) -> bool {
    c == '_' || c.is_alphabetic()
}

fn is_ident_continue(c: char) -> bool {
    c == '_' || c.is_alphanumeric()
}
