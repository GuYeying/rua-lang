//! 标准库：把 `std/` 下的 `.rua` 源码编进二进制。
//!
//! 标准库**不是**特殊模块。它和用户自己的 `game.entity` 一模一样：一个逻辑
//! 路径、一段源码、一个 `Revision`，走同一条 `load_module_graph` → `export_into`
//! → 字节码的路。区别只有一处 —— 源码不在文件系统里，在 `.rodata` 里。
//!
//! 两层加载的优先级写死：**`std.*` 先查内嵌表**。用户在磁盘上放一个
//! `std/result.rua` 也盖不掉它，线上行为不会因为运行目录里多了个文件而变。
//!
//! 没有源码的宿主模块（`std.reflect` 这种函数由 Rust 实现的）不在这张表里：
//! 它们由 `is_builtin_namespace` 认领，符号从 `ExternalSymbols` 来。

use rua_core::{LoaderError, ModuleLoader, ModuleSource, Revision};

/// `(逻辑路径, 源码)`。逻辑路径就是 `use` 里写的那串，段之间用 `.`。
const MODULES: &[(&str, &str)] = &[("std.result", include_str!("../../../std/result.rua"))];

/// 标准库加载器：先查内嵌表，查不到再交给下层（通常是文件系统）。
pub struct StdLoader {
    inner: Box<dyn ModuleLoader>,
}

impl StdLoader {
    pub fn new(inner: Box<dyn ModuleLoader>) -> Self {
        Self { inner }
    }

    /// 这个路径有没有内嵌源码。`graph` 用它区分「有源码的标准库模块」与
    /// 「只剩声明的宿主模块」—— 后者仍然跳过加载。
    pub fn has_source(path: &str) -> bool {
        MODULES.iter().any(|(p, _)| *p == path)
    }
}

impl ModuleLoader for StdLoader {
    fn load(&self, path: &str) -> Result<ModuleSource, LoaderError> {
        if let Some((p, text)) = MODULES.iter().find(|(p, _)| *p == path) {
            return Ok(ModuleSource {
                path: p.to_string(),
                text: text.to_string(),
                revision: Revision::of(text),
            });
        }
        self.inner.load(path)
    }

    fn exists(&self, path: &str) -> bool {
        Self::has_source(path) || self.inner.exists(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rua_core::MemoryLoader;

    fn loader() -> StdLoader {
        StdLoader::new(Box::new(MemoryLoader::new(vec![(
            "game.main".to_string(),
            "fn main() {}".to_string(),
        )])))
    }

    #[test]
    fn std_modules_come_from_the_binary() {
        let l = loader();
        let m = l.load("std.result").expect("标准库有内嵌源码");
        assert_eq!(m.path, "std.result");
        assert!(m.text.contains("enum Result"));
        assert!(l.exists("std.result"));
    }

    #[test]
    fn everything_else_falls_through() {
        let l = loader();
        assert!(l.exists("game.main"));
        assert!(matches!(l.load("nope"), Err(LoaderError::NotFound)));
    }

    #[test]
    fn revision_tracks_content() {
        let a = Revision::of("1");
        let b = Revision::of("2");
        assert_ne!(a, b);
        assert_eq!(a, Revision::of("1"));
    }
}
