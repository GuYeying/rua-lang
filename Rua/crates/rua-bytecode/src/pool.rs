//! 常量池与字符串池。
//!
//! 两张表都不参与 GC：**常量池里不许出现堆对象**（array / dict / object / number）。
//! 理由：常量表寿命长于任何 `Vm`，放堆对象就要跨 VM 追踪引用计数。

use std::collections::HashMap;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Const {
    None,
    Bool(bool),
    Int(i64),
    /// 按 `to_bits()` 去重：`0.0` 与 `-0.0` 视为不同（`Div` 行为不同）。
    Float(f64),
    /// 索引到 `strings`。
    Str(u32),
    /// 索引到函数表。
    Func(u32),
    /// `type_id`。
    Type(u32),
}

#[derive(Default)]
pub struct ConstantPool {
    pub strings: Vec<Box<str>>,
    pub consts: Vec<Const>,
    index: HashMap<StrKey, u32>,
    /// 常量去重索引。`Const` 里有 `f64`，派生不了 `Eq`/`Hash`，所以这张表
    /// 用 `ConstKey`（`Float` 落成 `to_bits()`）。
    ///
    /// **只跟 `push` 走**：`push_raw` 的占位槽、`set` 回填的槽都不进这张表 ——
    /// 否则多个 lambda 会挤到同一个哨兵槽里（见 `push_raw` 注释）。
    const_index: HashMap<ConstKey, u32>,
}

#[derive(PartialEq, Eq, Hash)]
enum StrKey {
    Text(String),
}

/// 可哈希的常量身份。`Float` 用 `to_bits()` 存：`0.0` 与 `-0.0` 不同，
/// NaN 的不同位模式也不同 —— 与原来 `same_const` 的口径一致。
#[derive(PartialEq, Eq, Hash)]
enum ConstKey {
    None,
    Bool(bool),
    Int(i64),
    Float(u64),
    Str(u32),
    Func(u32),
    Type(u32),
}

impl ConstKey {
    fn from(c: &Const) -> Self {
        match c {
            Const::None => ConstKey::None,
            Const::Bool(b) => ConstKey::Bool(*b),
            Const::Int(i) => ConstKey::Int(*i),
            Const::Float(f) => ConstKey::Float(f.to_bits()),
            Const::Str(i) => ConstKey::Str(*i),
            Const::Func(i) => ConstKey::Func(*i),
            Const::Type(i) => ConstKey::Type(*i),
        }
    }
}

impl ConstantPool {
    pub fn new() -> Self {
        Self::default()
    }

    /// 从镜像重建：`strings` / `consts` 已完整，去重索引按内容重排。
    ///
    /// `.ruab` 只写内容不写 `index`（索引表是纯加速结构）。重复的字符串
    /// 保留第一次出现的位置，与 `intern_str` 的语义一致。
    pub fn from_parts(strings: Vec<Box<str>>, consts: Vec<Const>) -> Self {
        let mut index = HashMap::with_capacity(strings.len());
        for (i, s) in strings.iter().enumerate() {
            index
                .entry(StrKey::Text(s.to_string()))
                .or_insert(i as u32);
        }
        let mut const_index = HashMap::with_capacity(consts.len());
        for (i, c) in consts.iter().enumerate() {
            // 重复的常量保留第一次出现的位置，与 `push` 的语义一致。
            const_index.entry(ConstKey::from(c)).or_insert(i as u32);
        }
        Self {
            strings,
            consts,
            index,
            const_index,
        }
    }

    /// 字符串 intern：同内容只存一份。`"hp"` 这类字段名在字节码里会出现很多次。
    pub fn intern_str(&mut self, s: &str) -> u32 {
        if let Some(&idx) = self.index.get(&StrKey::Text(s.to_string())) {
            return idx;
        }
        let idx = self.strings.len() as u32;
        self.strings.push(s.into());
        self.index.insert(StrKey::Text(s.to_string()), idx);
        idx
    }

    pub fn str_at(&self, idx: u32) -> &str {
        &self.strings[idx as usize]
    }

    /// 常量去重并返回索引。查表是 O(1)；原来这里是 `consts.iter().position`
    /// 线性扫，池子涨到几千个常量时每个新插入都全表扫一遍（编译期 O(n²)）。
    pub fn push(&mut self, c: Const) -> u32 {
        let key = ConstKey::from(&c);
        if let Some(&pos) = self.const_index.get(&key) {
            return pos;
        }
        let pos = self.consts.len() as u32;
        self.consts.push(c);
        self.const_index.insert(key, pos);
        pos
    }

    pub fn at(&self, idx: u32) -> Const {
        self.consts[idx as usize]
    }

    /// 不去重地追加。给"占位后回填"用：`Func(u32::MAX)` 这类哨兵如果走去重，
    /// 多个 lambda 会挤到同一个槽里。
    pub fn push_raw(&mut self, c: Const) -> u32 {
        let pos = self.consts.len() as u32;
        self.consts.push(c);
        pos
    }

    /// 回填：把占位常量换成真实值（lambda 的函数下标要等函数表排定才知道）。
    ///
    /// 索引跟着换：旧键移除，新键登记，回填之后这个槽仍参与后续去重 ——
    /// 与原来线性扫描整表的行为一致。
    pub fn set(&mut self, idx: u32, c: Const) {
        let old = &self.consts[idx as usize];
        self.const_index.remove(&ConstKey::from(old));
        self.consts[idx as usize] = c;
        self.const_index.insert(ConstKey::from(&c), idx as u32);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strings_are_interned() {
        let mut p = ConstantPool::new();
        let a = p.intern_str("hp");
        let b = p.intern_str("hp");
        assert_eq!(a, b);
        assert_eq!(p.strings.len(), 1);
        assert_eq!(p.str_at(a), "hp");
    }

    #[test]
    fn signed_zero_is_distinct() {
        let mut p = ConstantPool::new();
        let a = p.push(Const::Float(0.0));
        let b = p.push(Const::Float(-0.0));
        assert_ne!(a, b);
    }

    #[test]
    fn ints_are_deduped() {
        let mut p = ConstantPool::new();
        assert_eq!(p.push(Const::Int(7)), p.push(Const::Int(7)));
    }

    #[test]
    fn placeholder_backfill_still_dedupes() {
        // `Func(u32::MAX)` 由 `push_raw` 占位，`set` 回填成真实下标；
        // 回填后再推同一个函数下标，应当命中回填槽。
        let mut p = ConstantPool::new();
        let slot = p.push_raw(Const::Func(u32::MAX));
        p.set(slot, Const::Func(42));
        assert_eq!(p.push(Const::Func(42)), slot);
    }

    #[test]
    fn raw_slots_are_not_deduped() {
        // 哨兵必须各自占槽：走去重会把多个 lambda 挤到同一个槽里。
        let mut p = ConstantPool::new();
        let a = p.push_raw(Const::Func(u32::MAX));
        let b = p.push_raw(Const::Func(u32::MAX));
        assert_ne!(a, b);
    }

    #[test]
    fn many_constants_are_deduped_by_index() {
        let mut p = ConstantPool::new();
        for i in 0..1000 {
            p.push(Const::Int(i % 50));
        }
        assert_eq!(p.consts.len(), 50);
    }
}
