//! 编译期诊断。
//!
//! 与 `rua_core::RuaError` 刻意分开：诊断一次可以有多条、不 fail-fast（rustc 风格），
//! 且只在编译阶段产生。

use rua_core::Span;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    Error,
    Warning,
    Note,
}

#[derive(Clone, Debug)]
pub struct Diagnostic {
    pub severity: Severity,
    pub message: String,
    pub span: Span,
    pub notes: Vec<String>,
}

impl Diagnostic {
    pub fn error(message: impl Into<String>, span: Span) -> Self {
        Self {
            severity: Severity::Error,
            message: message.into(),
            span,
            notes: Vec::new(),
        }
    }

    pub fn warning(message: impl Into<String>, span: Span) -> Self {
        Self {
            severity: Severity::Warning,
            message: message.into(),
            span,
            notes: Vec::new(),
        }
    }

    pub fn with_note(mut self, note: impl Into<String>) -> Self {
        self.notes.push(note.into());
        self
    }
}

/// 一次编译收集到的全部诊断。不在第一条错误处停下。
#[derive(Default)]
pub struct DiagnosticBag {
    items: Vec<Diagnostic>,
}

impl DiagnosticBag {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, d: Diagnostic) {
        self.items.push(d);
    }

    pub fn extend(&mut self, other: impl IntoIterator<Item = Diagnostic>) {
        self.items.extend(other);
    }

    pub fn has_errors(&self) -> bool {
        self.items.iter().any(|d| d.severity == Severity::Error)
    }

    pub fn error_count(&self) -> usize {
        self.items
            .iter()
            .filter(|d| d.severity == Severity::Error)
            .count()
    }

    pub fn items(&self) -> &[Diagnostic] {
        &self.items
    }

    pub fn into_items(self) -> Vec<Diagnostic> {
        self.items
    }
}

impl Severity {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
            Self::Note => "note",
        }
    }
}

/// 把一条诊断渲染成人能读的形式（编译器风格）：
///
/// ```text
/// game/main.rua:12:9: error: 期望表达式，实际是 `}`
///     let x =
///         ^
///   = 提示：let 必须带初始值
/// ```
pub fn render(d: &Diagnostic, src: &str, path: &str) -> String {
    let mut out = format!(
        "{}:{}:{}: {}: {}",
        path,
        d.span.line,
        d.span.col,
        d.severity.as_str(),
        d.message
    );

    if d.span.line > 0 {
        if let Some(line) = src.lines().nth(d.span.line as usize - 1) {
            let gutter = format!("{:>4} | ", d.span.line);
            out.push('\n');
            out.push_str(&gutter);
            out.push_str(line);

            // 制表符按一格算，避免箭头飘走
            let col = (d.span.col as usize).max(1);
            let width = if d.span.end > d.span.start {
                ((d.span.end - d.span.start) as usize).clamp(1, 40)
            } else {
                1
            };
            out.push('\n');
            out.push_str(&" ".repeat(gutter.len() + col - 1));
            out.push('^');
            out.push_str(&"~".repeat(width.saturating_sub(1)));
        }
    }

    for note in &d.notes {
        out.push_str("\n  = ");
        out.push_str(note);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_points_at_the_line() {
        let src = "fn f() {\n    let x = \n}\n";
        let d = Diagnostic::error("expected an expression", Span::new(19, 20, 2, 13))
            .with_note("`let` requires an initial value");
        let text = render(&d, src, "a.rua");
        assert!(text.starts_with("a.rua:2:13: error: expected an expression"), "{text}");
        assert!(text.contains("    let x = "), "{text}");
        assert!(text.contains("^"), "{text}");
        assert!(text.contains("= `let` requires an initial value"), "{text}");
    }

    #[test]
    fn render_survives_empty_source() {
        let d = Diagnostic::error("x", Span::empty());
        let text = render(&d, "", "a.rua");
        assert!(text.contains("error: x"));
    }
}
