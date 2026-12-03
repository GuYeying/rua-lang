//! 分槽 arena 与代际位。
//!
//! v1 不做压缩、不做分块增长；先把"按索引访问 + 悬垂检测"这件事做对。
//! 生产环境里的性能瓶颈几乎不会在 arena 的索引换算上。

use crate::value::GcRef;

struct Entry<T> {
    value: Option<T>,
    generation: u8,
}

pub struct Arena<T> {
    entries: Vec<Entry<T>>,
    free: Vec<u32>,
    live: usize,
}

impl<T> Arena<T> {
    pub const fn new() -> Self {
        Self {
            entries: Vec::new(),
            free: Vec::new(),
            live: 0,
        }
    }

    pub fn with_capacity(cap: usize) -> Self {
        Self {
            entries: Vec::with_capacity(cap),
            free: Vec::new(),
            live: 0,
        }
    }

    pub fn insert(&mut self, value: T) -> GcRef {
        self.live += 1;
        if let Some(index) = self.free.pop() {
            let entry = &mut self.entries[index as usize];
            debug_assert!(entry.value.is_none());
            entry.value = Some(value);
            GcRef::new(index, entry.generation)
        } else {
            let index = self.entries.len() as u32;
            self.entries.push(Entry {
                value: Some(value),
                generation: 0,
            });
            GcRef::new(index, 0)
        }
    }

    fn entry(&self, r: GcRef) -> Option<&Entry<T>> {
        let entry = self.entries.get(r.index() as usize)?;
        if entry.generation == r.generation() {
            Some(entry)
        } else {
            None
        }
    }

    pub fn get(&self, r: GcRef) -> Option<&T> {
        self.entry(r)?.value.as_ref()
    }

    pub fn get_mut(&mut self, r: GcRef) -> Option<&mut T> {
        let expected = r.generation();
        let entry = self.entries.get_mut(r.index() as usize)?;
        if entry.generation != expected {
            return None;
        }
        entry.value.as_mut()
    }

    /// 移除并返回对象。代际位自增，旧 `GcRef` 从此查不到（悬垂检测）。
    pub fn remove(&mut self, r: GcRef) -> Option<T> {
        let expected = r.generation();
        let index = r.index() as usize;
        let entry = self.entries.get_mut(index)?;
        if entry.generation != expected {
            return None;
        }
        entry.generation = entry.generation.wrapping_add(1);
        let value = entry.value.take();
        if value.is_some() {
            self.live -= 1;
            self.free.push(index as u32);
        }
        value
    }

    pub fn len(&self) -> usize {
        self.live
    }

    pub fn is_empty(&self) -> bool {
        self.live == 0
    }

    /// 总槽位数（含删除留下的空洞）。GC 用它定标记位图大小。
    pub fn slots(&self) -> usize {
        self.entries.len()
    }

    /// 当前所有存活对象的引用。GC 标记完扫这一遍做清除。
    pub fn iter_ids(&self) -> impl Iterator<Item = GcRef> + '_ {
        self.entries.iter().enumerate().filter_map(|(i, e)| {
            if e.value.is_some() {
                Some(GcRef::new(i as u32, e.generation))
            } else {
                None
            }
        })
    }
}

impl<T> Default for Arena<T> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn insert_get_remove_roundtrip() {
        let mut a: Arena<u32> = Arena::new();
        let r = a.insert(7);
        assert_eq!(a.get(r), Some(&7));
        assert_eq!(a.remove(r), Some(7));
        assert_eq!(a.get(r), None);
        assert_eq!(a.len(), 0);
    }

    #[test]
    fn stale_ref_is_rejected_after_reuse() {
        let mut a: Arena<u32> = Arena::new();
        let old = a.insert(1);
        a.remove(old);
        let new = a.insert(2);
        assert_eq!(old.index(), new.index());
        assert_ne!(old.generation(), new.generation());
        assert_eq!(a.get(old), None);
        assert_eq!(a.get(new), Some(&2));
    }
}
