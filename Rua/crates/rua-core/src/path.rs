//! 模块路径的公共规则（ADR-078）。
//!
//! 模块逻辑名用 `.` 分段（`a.b`，和 loader 的 `a/b.rua` 对应），
//! 源码里的路径用 `::` 分段。这两条转换放在这里，`rua-syntax`（路径归一化）、
//! `rua-analysis`（`use` 解析）共用一份，避免两处规则漂移。

/// 模块路径拼接：`a` + [`b`, `c`] = `a.b.c`。
///
/// `base` 与 `root`（入口模块的逻辑名）相等时视作 **crate 根作用域**：
/// 根模块的子模块直接挂在根下（`a` 而不是 `main.a`），因为根目录里的
/// `a.rua` 就叫 `a` —— 这是"内联 `mod` ≡ 同目录文件"能成立的前提。
pub fn join_module(base: &str, segs: &[String], root: &str) -> String {
    let mut s = if base == root {
        String::new()
    } else {
        base.to_string()
    };
    for x in segs {
        if !s.is_empty() {
            s.push('.');
        }
        s.push_str(x);
    }
    s
}

/// 把 `crate::` / `self::` / `super::` 前缀折成基线模块。
///
/// 返回 `(基线模块, 已消费段数)`。基线为空 = crate 根作用域；
/// 基线等于 `root` = 根模块本身（两者在 [`join_module`] 里等价）。
pub fn split_module_prefix(path: &[String], cur: &str, root: &str) -> (String, usize) {
    match path.first().map(String::as_str) {
        Some("crate") => (String::new(), 1),
        Some("self") => (
            if cur.is_empty() {
                root.to_string()
            } else {
                cur.to_string()
            },
            1,
        ),
        Some("super") => {
            let mut base = if cur.is_empty() {
                root.to_string()
            } else {
                cur.to_string()
            };
            let mut i = 0;
            while path.get(i).map(String::as_str) == Some("super") {
                base = match base.rsplit_once('.') {
                    Some((p, _)) => p.to_string(),
                    None => String::new(),
                };
                i += 1;
            }
            (base, i)
        }
        _ => (String::new(), 0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn segs(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn root_children_hang_off_the_crate_root() {
        assert_eq!(join_module("main", &segs(&["a"]), "main"), "a");
        assert_eq!(join_module("a", &segs(&["b"]), "main"), "a.b");
    }

    #[test]
    fn prefixes_fold_into_a_base() {
        assert_eq!(split_module_prefix(&segs(&["crate", "a"]), "x.y", "main"), ("".into(), 1));
        assert_eq!(split_module_prefix(&segs(&["self", "f"]), "a.b", "main"), ("a.b".into(), 1));
        assert_eq!(split_module_prefix(&segs(&["super", "f"]), "a.b", "main"), ("a".into(), 1));
        assert_eq!(
            split_module_prefix(&segs(&["super", "super", "f"]), "a.b", "main"),
            ("".into(), 2)
        );
        assert_eq!(split_module_prefix(&segs(&["a", "f"]), "x", "main"), ("".into(), 0));
    }
}
