//! 编译缓存。
//!
//! **默认不启用**：编译器不读也不写缓存，每次 `use` 都重新编译。
//! 是否缓存、缓在内存还是磁盘，由宿主决定（设计文档 §6.3）。
//!
//! 理由：隐式缓存会把"改了代码却在跑旧版本"变成最难定位的一类 bug。
//! 这种能力必须由使用方主动承担。

use std::collections::HashMap;
use std::sync::Arc;

use rua_bytecode::Unit;
use rua_core::Revision;

#[derive(Clone, PartialEq, Eq, Hash)]
struct Key {
    path: String,
    revision: Revision,
}

/// 内存缓存：`(路径, revision) → Arc<Unit>`。
///
/// 只有被显式放进 `Compiler`（`Compiler::with_cache`）时才生效。
#[derive(Default)]
pub struct CompileCache {
    entries: HashMap<Key, Arc<Unit>>,
}

impl CompileCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, path: &str, revision: Revision) -> Option<Arc<Unit>> {
        let key = Key {
            path: path.to_string(),
            revision,
        };
        self.entries.get(&key).cloned()
    }

    pub fn insert(&mut self, path: &str, revision: Revision, unit: Arc<Unit>) {
        self.entries.insert(
            Key {
                path: path.to_string(),
                revision,
            },
            unit,
        );
    }

    /// 摘掉某个模块的所有版本（热重载与 `module.unload` 用）。返回摘掉的条数。
    pub fn invalidate(&mut self, path: &str) -> usize {
        let before = self.entries.len();
        self.entries.retain(|k, _| k.path != path);
        before - self.entries.len()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(name: &str) -> Arc<Unit> {
        Arc::new(Unit {
            name: name.to_string(),
            functions: Vec::new(),
            symbols: Vec::new(),
            types: Vec::new(),
            hosts: Vec::new(),
        })
    }

    #[test]
    fn hit_requires_same_revision() {
        let mut c = CompileCache::new();
        c.insert("a.b", Revision(1), unit("a.b"));
        assert!(c.get("a.b", Revision(1)).is_some());
        assert!(c.get("a.b", Revision(2)).is_none());
        assert!(c.get("x.y", Revision(1)).is_none());
    }

    #[test]
    fn invalidate_removes_all_versions() {
        let mut c = CompileCache::new();
        c.insert("a.b", Revision(1), unit("a.b"));
        c.insert("a.b", Revision(2), unit("a.b"));
        c.insert("c.d", Revision(1), unit("c.d"));
        assert_eq!(c.len(), 3);
        assert_eq!(c.invalidate("a.b"), 2);
        assert_eq!(c.len(), 1);
    }
}
