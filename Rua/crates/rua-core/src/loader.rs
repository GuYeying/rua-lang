//! 模块加载器：全语言唯一的外部 IO 抽象。
//!
//! 三条约束（设计文档 §6.2）：
//! 1. 由宿主以 `&dyn` 注入，**不能**是脚本回调 —— `use` 发生在编译期，脚本还没跑起来。
//! 2. 必须同步 —— 编译期没有 await。
//! 3. 三类错误不许合并 —— `NotFound` 可继续编译，`Io` / `Refused` 必须中断。

use std::path::PathBuf;

/// 不透明版本号，参与编译缓存 key。默认实现给内容哈希。
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Revision(pub u64);

impl Revision {
    /// 内容哈希：同样的文本永远同样的版本号。
    ///
    /// 文件系统与内存 loader 用它；标准库把源码编进二进制，也用它 ——
    /// 换一版标准库就换一次 revision，缓存不会串。
    pub fn of(text: &str) -> Revision {
        Revision(fnv1a(text.as_bytes()))
    }
}

#[derive(Clone, Debug)]
pub struct ModuleSource {
    /// 规范化后的逻辑路径（如 `game.entity`），用于去重与诊断。
    pub path: String,
    pub text: String,
    pub revision: Revision,
}

#[derive(Clone, Debug)]
pub enum LoaderError {
    /// 模块不存在。可恢复：编译器可以继续解析其它模块，一次报出全部缺失。
    NotFound,
    /// 设备 / 权限 / 网络故障。必须中断。
    Io(String),
    /// 策略拒绝（沙箱白名单未命中）。必须中断。
    Refused(String),
}

pub trait ModuleLoader {
    fn load(&self, path: &str) -> Result<ModuleSource, LoaderError>;
    fn exists(&self, path: &str) -> bool;

    /// 逻辑名对应的**显示路径**，只用于诊断。
    ///
    /// 默认按 `a/b.rua` 推导；文件系统实现返回真实路径（ADR-078：诊断要指到
    /// 真正含这段代码的文件，而不是由模块名猜出来的路径）。
    fn display_path(&self, path: &str) -> String {
        format!("{}.rua", path.replace('.', "/"))
    }
}

/// 文件系统实现：`game.entity` → `<root>/game/entity.rua`。
pub struct FsLoader {
    root: PathBuf,
}

impl FsLoader {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    fn resolve(&self, path: &str) -> PathBuf {
        let mut p = self.root.clone();
        let rel = path.replace('.', "/");
        p.push(format!("{rel}.rua"));
        p
    }
}

impl ModuleLoader for FsLoader {
    fn load(&self, path: &str) -> Result<ModuleSource, LoaderError> {
        let file = self.resolve(path);
        let text = std::fs::read_to_string(&file).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => LoaderError::NotFound,
            _ => LoaderError::Io(e.to_string()),
        })?;
        let revision = Revision(fnv1a(text.as_bytes()));
        Ok(ModuleSource {
            path: path.to_string(),
            text,
            revision,
        })
    }

    fn exists(&self, path: &str) -> bool {
        self.resolve(path).is_file()
    }

    fn display_path(&self, path: &str) -> String {
        self.resolve(path).display().to_string()
    }
}

/// 内存实现，供测试与"宿主预取后编译"的场景使用。
pub struct MemoryLoader {
    modules: Vec<(String, String)>,
}

impl MemoryLoader {
    pub fn new(modules: impl IntoIterator<Item = (String, String)>) -> Self {
        Self {
            modules: modules.into_iter().collect(),
        }
    }
}

impl ModuleLoader for MemoryLoader {
    fn load(&self, path: &str) -> Result<ModuleSource, LoaderError> {
        self.modules
            .iter()
            .find(|(p, _)| p == path)
            .map(|(p, text)| ModuleSource {
                path: p.clone(),
                text: text.clone(),
                revision: Revision(fnv1a(text.as_bytes())),
            })
            .ok_or(LoaderError::NotFound)
    }

    fn exists(&self, path: &str) -> bool {
        self.modules.iter().any(|(p, _)| p == path)
    }
}

/// 临时哈希（FNV-1a 64）。M2 换成 blake3：现在不引入外部依赖，
/// 且缓存 key 的语义只需"内容变则变"。
fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_loader_returns_source_and_revision() {
        let loader = MemoryLoader::new([("a.b".to_string(), "fn f() {}".to_string())]);
        let src = loader.load("a.b").unwrap();
        assert_eq!(src.path, "a.b");
        assert!(src.revision.0 != 0);
        assert!(loader.exists("a.b"));
        assert!(matches!(loader.load("nope"), Err(LoaderError::NotFound)));
    }

    #[test]
    fn revision_changes_with_content() {
        let a = MemoryLoader::new([("m".to_string(), "1".to_string())]);
        let b = MemoryLoader::new([("m".to_string(), "2".to_string())]);
        assert_ne!(
            a.load("m").unwrap().revision,
            b.load("m").unwrap().revision
        );
    }
}
