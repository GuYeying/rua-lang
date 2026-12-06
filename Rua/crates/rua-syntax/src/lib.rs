//! 词法与语法：lexer、AST、parser、诊断。
//!
//! 只负责"文本 → 树"，不查符号、不做类型检查、不生成字节码。
//! 语言子集见设计文档 §2.2 的裁剪表。
//!
//! ```text
//! let (module, diags) = rua_syntax::parse_source(src);
//! ```

pub mod ast;
pub mod diagnostic;
pub mod lexer;
pub mod parser;
pub mod paths;

pub use ast::{
    AssignOp, BinOp, Block, EnumDecl, Expr, ExprKind, FieldDecl, FnDecl, ImplDecl, Item, LetStmt,
    MatchArm, Module, Param, Path, Pattern, PatternKind, Stmt, StrPiece, StructDecl, TraitDecl,
    TypeRef, UnOp, UseDecl, UseItem, Variant, VariantKind,
};
pub use diagnostic::{render, Diagnostic, DiagnosticBag, Severity};
pub use lexer::{Keyword, Lexer, Lit, Punct, StrLit, StrPart, Token, TokenKind};
pub use parser::{parse_expr_source, parse_source, Parser};

// Span 定义在 core：运行时错误也要用它，不能只属于前端。
pub use rua_core::Span;
