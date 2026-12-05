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
}

#[derive(PartialEq, Eq, Hash)]
enum StrKey {
    Text(String),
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
        Self {
            strings,
            consts,
            index,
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

    /// 常量去重并返回索引。
    pub fn push(&mut self, c: Const) -> u32 {
        if let Some(pos) = self.consts.iter().position(|x| same_const(x, &c)) {
            return pos as u32;
        }
        let pos = self.consts.len() as u32;
        self.consts.push(c);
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
    pub fn set(&mut self, idx: u32, c: Const) {
        self.consts[idx as usize] = c;
    }
}

fn same_const(a: &Const, b: &Const) -> bool {
    match (a, b) {
        (Const::Float(x), Const::Float(y)) => x.to_bits() == y.to_bits(),
        _ => a == b,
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
}
