//! 紧凑字典：Python 3.6+ 的 `compact dict` 结构。
//!
//! 两个数组分工：
//!
//! - `entries`：按**插入顺序**连续存放 `{hash, key, value}`。迭代就是顺着走，
//!   没有哈希表那种"跳来跳去"的 cache miss。
//! - `indices`：长度是 2 的幂的稀疏表，存 `entry 下标 + 1`；`0` 表示空槽，
//!   [`TOMBSTONE`] 表示"这里删过东西"（探测链不能在这里断）。
//!
//! 为什么不用 `HashMap`：Rust 的 `HashMap` 既不保插入顺序也不保证紧凑。
//! 这个结构两样都有，哈希表那几项操作还是摊还 O(1)。
//!
//! 为什么抄 Python 而不是 `indexmap`：`indexmap` 用的就是这套思路（它最初
//! 叫 `ordermap`，文档里写明"inspired by Python 3.6's new dict implementation"），
//! 但工程约束是**零外部依赖**，所以按论文级描述自己写一遍：`indices` + `entries`
//! 两张表 + 伪随机探测。`indexmap` 另外用 `hashbrown` 的 SIMD 探测，那个才是
//! 它快的原因，不是这套布局。
//!
//! 哈希是 FxHash / FNV-1a 风格，**不是 SipHash**：key 来自脚本自己，没有
//! "外部输入构造碰撞"的威胁模型。Python 用 SipHash 是因为它跑不受信代码，
//! 且 `str` 的哈希要跨进程稳定（我们有 `.ruac` 的话才需要，现在没有）。

use crate::value::{GcRef, Value};

/// 删除标记。不能是 `0`（那是空槽），也不能是合法下标。
pub const TOMBSTONE: u32 = u32::MAX;

/// 最小容量。8 个槽能让小 dict 不扩容就装下 5 个键。
const MIN_CAPACITY: usize = 8;

/// FxHash 的乘子（rustc 内部用的那个）。
const FX_SEED: u64 = 0x51_7c_c1_b7_27_22_0a_95;

/// FNV-1a 的初始值与质数。
const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x100_0000_01b3;

/// 探测序列里的扰动位移（CPython 的 `PERTURB_SHIFT`）。
const PERTURB_SHIFT: u32 = 5;

/// 取字符串内容。dict 不复制字符串，比较 key 时要问 VM 要原文。
///
/// `rua-core` 不依赖 `rua-vm`，所以这里开一个 trait，由 VM 实现。
/// 泛型单态化，调用点没有虚表开销。
pub trait StrStore {
    fn str_at(&self, r: GcRef) -> &str;
}

#[derive(Clone)]
struct Entry {
    hash: u64,
    key: Value,
    value: Value,
    live: bool,
}

/// 紧凑字典。插入有序；删除后重新插入同一个键会**回到原位**（复用空洞），
/// 与 Python 一致。
#[derive(Clone)]
pub struct Dict {
    entries: Vec<Entry>,
    /// 稀疏表，长度是 2 的幂。
    indices: Vec<u32>,
    /// 已删除、可复用的 entry 下标。
    free_entries: Vec<u32>,
    /// 存活键数。
    len: usize,
}

impl Dict {
    pub fn new() -> Self {
        Self::with_capacity(MIN_CAPACITY)
    }

    pub fn with_capacity(cap: usize) -> Self {
        let cap = cap.max(MIN_CAPACITY).next_power_of_two();
        Self {
            entries: Vec::new(),
            indices: vec![0; cap],
            free_entries: Vec::new(),
            len: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// 按插入顺序遍历 `(key, value)`。删除留下的空洞自动跳过。
    pub fn iter(&self) -> impl Iterator<Item = (&Value, &Value)> {
        self.entries
            .iter()
            .filter(|e| e.live)
            .map(|e| (&e.key, &e.value))
    }

    pub fn keys(&self) -> impl Iterator<Item = &Value> {
        self.iter().map(|(k, _)| k)
    }

    pub fn values(&self) -> impl Iterator<Item = &Value> {
        self.iter().map(|(_, v)| v)
    }

    /// 按插入顺序取第 `i` 个**存活**项（跳过删除留下的空洞）。
    ///
    /// 给 `as dict<K, V>` 的深验用（ADR-032）：那条路径要在字节码里做
    /// `for i in 0..len` 的循环，需要的正是"第 i 个还活着的项"。
    ///
    /// 不暴露 `entries[i]`：那会绕过空洞与 `live` 标记，把内部布局变成
    /// 调用方的约定。代价是 O(n) 一次 —— 整段遍历 O(n²)，但这是显式写下的
    /// 断言、字典通常只有几十项，而且只在 `as dict<K, V>` 这一条冷路径上。
    pub fn nth(&self, i: usize) -> Option<(&Value, &Value)> {
        self.iter().nth(i)
    }

    /// 读。缺键返回 `None` —— 和"存了一个 `Value::None`"不区分，
    /// 要区分用 [`Self::contains`]（设计文档 §5.4）。
    pub fn get<S: StrStore>(&self, strs: &S, key: &Value) -> Option<&Value> {
        let hash = hash_key(strs, key)?;
        let at = self.lookup(strs, hash, key)?;
        Some(&self.entries[at].value)
    }

    pub fn contains<S: StrStore>(&self, strs: &S, key: &Value) -> bool {
        hash_key(strs, key)
            .and_then(|h| self.lookup(strs, h, key))
            .is_some()
    }

    /// 写。返回被覆盖的旧值。
    ///
    /// key 类型不在 `None | bool | int | string` 里 → `Err`：那是调用方的
    /// 类型错误，不是"没找到"。
    pub fn insert<S: StrStore>(
        &mut self,
        strs: &S,
        key: Value,
        value: Value,
    ) -> Result<Option<Value>, DictError> {
        let hash = hash_key(strs, &key).ok_or(DictError::BadKey)?;

        if let Some(at) = self.lookup(strs, hash, &key) {
            let old = std::mem::replace(&mut self.entries[at].value, value);
            return Ok(Some(old));
        }

        // 负载因子 2/3：`len` 到了容量的 2/3 就翻倍。CPython 用的是同一个阈值。
        if (self.len + 1) * 3 >= self.indices.len() * 2 {
            self.resize(self.indices.len() * 2);
        }

        // 先挑 entry 位置：优先复用删除留下的空洞，否则追加。
        // 复用空洞 = "删掉再插同一个键会回到原位"，与 Python 行为一致。
        let at = match self.free_entries.pop() {
            Some(i) => {
                let e = &mut self.entries[i as usize];
                e.hash = hash;
                e.key = key;
                e.value = value;
                e.live = true;
                i as usize
            }
            None => {
                self.entries.push(Entry {
                    hash,
                    key,
                    value,
                    live: true,
                });
                self.entries.len() - 1
            }
        };

        self.place(hash, at);
        self.len += 1;
        Ok(None)
    }

    /// 删。返回被删的值。
    pub fn remove<S: StrStore>(&mut self, strs: &S, key: &Value) -> Option<Value> {
        let hash = hash_key(strs, key)?;
        let at = self.lookup(strs, hash, key)?;

        // 把 indices 里指向这一格的位置改成墓碑，探测链才不会断。
        let slot = self.slot_of(hash, at);
        self.indices[slot] = TOMBSTONE;

        let e = &mut self.entries[at];
        e.live = false;
        e.key = Value::None;
        let old = std::mem::replace(&mut e.value, Value::None);
        self.free_entries.push(at as u32);
        self.len -= 1;
        Some(old)
    }

    // ------------------------------------------------------------ 内部

    /// 探测序列：`i = (i * 5 + perturb + 1) & mask`，`perturb` 每次右移 5 位。
    ///
    /// 这是 CPython 的 `PERTURB_SHIFT = 5` 那套。效果是哈希低位相同的键
    /// 不会一直撞在相邻槽里 —— 纯线性探测在长链上会退化。
    fn probe(&self, hash: u64) -> Probe {
        let mask = self.indices.len() - 1;
        Probe {
            mask,
            i: (hash as usize) & mask,
            perturb: hash,
            left: mask + 1,
        }
    }

    /// 找到 key 所在的 entry 下标。
    fn lookup<S: StrStore>(&self, strs: &S, hash: u64, key: &Value) -> Option<usize> {
        for slot in self.probe(hash) {
            let idx = self.indices[slot];
            if idx == 0 {
                return None;
            }
            if idx == TOMBSTONE {
                continue;
            }
            let e = &self.entries[(idx - 1) as usize];
            if e.hash == hash && key_eq(strs, &e.key, key) {
                return Some((idx - 1) as usize);
            }
        }
        None
    }

    /// 找 entry `at` 在 indices 里的槽（用于删除时打墓碑）。
    fn slot_of(&self, hash: u64, at: usize) -> usize {
        let want = at as u32 + 1;
        for slot in self.probe(hash) {
            if self.indices[slot] == want {
                return slot;
            }
        }
        // 不可能：place 刚写过它，中间没有会破坏链的操作。
        debug_assert!(false, "entry {at} is not on its own probe chain");
        0
    }

    /// 为 entry `at` 找一个空槽并写入。
    ///
    /// 优先用墓碑（这样长寿命 dict 反复增删不会让 indices 无限膨胀），
    /// 其次才是真正的空槽。
    fn place(&mut self, hash: u64, at: usize) {
        let want = at as u32 + 1;
        let mut tomb: Option<usize> = None;
        let mask = self.indices.len() - 1;
        let mut i = (hash as usize) & mask;
        let mut perturb = hash;
        loop {
            let cur = self.indices[i];
            if cur == 0 {
                // 空槽：链到头了。墓碑如果更早出现就用墓碑，否则用这里。
                self.indices[tomb.unwrap_or(i)] = want;
                return;
            }
            if cur == TOMBSTONE && tomb.is_none() {
                tomb = Some(i);
            }
            perturb >>= PERTURB_SHIFT;
            i = (i.wrapping_mul(5).wrapping_add(perturb as usize).wrapping_add(1)) & mask;
        }
    }

    fn resize(&mut self, new_cap: usize) {
        let new_cap = new_cap.next_power_of_two();
        // 重建 indices：订阅者只有 live 的 entry，墓碑随旧表一起丢掉。
        self.indices = vec![0; new_cap];
        let mask = new_cap - 1;
        for (at, e) in self.entries.iter().enumerate() {
            if !e.live {
                continue;
            }
            let want = at as u32 + 1;
            let mut i = (e.hash as usize) & mask;
            let mut perturb = e.hash;
            while self.indices[i] != 0 {
                perturb >>= PERTURB_SHIFT;
                i = (i.wrapping_mul(5).wrapping_add(perturb as usize).wrapping_add(1)) & mask;
            }
            self.indices[i] = want;
        }
        // 重建后 entries 里的空洞已经不影响任何东西，但仍可复用，保留 free_entries。
    }
}

impl Default for Dict {
    fn default() -> Self {
        Self::new()
    }
}

/// 探测迭代器：只负责算下标序列，不看内容。
///
/// `left` 是兜底上限（表大小）：探测链在满表/全墓碑的极端情况下可能走不完一圈，
/// 没有上限就是死循环。正常路径都在遇到 `0` 时提前 `return`。
struct Probe {
    mask: usize,
    i: usize,
    perturb: u64,
    left: usize,
}

impl Iterator for Probe {
    type Item = usize;

    fn next(&mut self) -> Option<usize> {
        if self.left == 0 {
            return None;
        }
        self.left -= 1;
        let cur = self.i;
        self.perturb >>= PERTURB_SHIFT;
        self.i = (self.i
            .wrapping_mul(5)
            .wrapping_add(self.perturb as usize)
            .wrapping_add(1))
            & self.mask;
        Some(cur)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DictError {
    /// key 类型不在 `None | bool | int | string` 里（§5.4）。
    BadKey,
}

fn hash_key<S: StrStore>(strs: &S, k: &Value) -> Option<u64> {
    Some(match k {
        Value::None => 0x9e37_79b9_7f4a_7c15,
        Value::Bool(b) => fx(*b as u64),
        Value::Int(i) => fx(*i as u64),
        Value::Str(r) => fnv(strs.str_at(*r).as_bytes()),
        _ => return None,
    })
}

fn fx(x: u64) -> u64 {
    x.wrapping_mul(FX_SEED)
}

fn fnv(bytes: &[u8]) -> u64 {
    let mut h = FNV_OFFSET;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(FNV_PRIME);
    }
    h
}

fn key_eq<S: StrStore>(strs: &S, a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::None, Value::None) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Int(x), Value::Int(y)) => x == y,
        (Value::Str(x), Value::Str(y)) => strs.str_at(*x) == strs.str_at(*y),
        // `true` 和 `1` 不是同一个键：Rua 不做 Python 那种隐式等价
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试用的字符串表：按 `GcRef` 的 index 查。
    struct Strs(Vec<&'static str>);

    impl StrStore for Strs {
        fn str_at(&self, r: GcRef) -> &str {
            self.0[r.index() as usize]
        }
    }

    fn strs() -> Strs {
        Strs(vec!["a", "b", "c", "d", "e", "f", "g", "h"])
    }

    fn s(i: u32) -> Value {
        Value::Str(GcRef::new(i, 0))
    }

    fn key_str<'a>(st: &'a Strs, k: &Value) -> &'a str {
        match k {
            Value::Str(r) => st.str_at(*r),
            other => panic!("expected a string key, got {other:?}"),
        }
    }

    /// `Value` 刻意没实现 `PartialEq`（`NaN` 之类），测试里用这个取整数。
    fn int(v: &Value) -> i64 {
        match v {
            Value::Int(i) => *i,
            other => panic!("expected an int, got {other:?}"),
        }
    }

    fn opt_int(v: Option<&Value>) -> Option<i64> {
        v.map(int)
    }

    #[test]
    fn insert_get_roundtrip() {
        let st = strs();
        let mut d = Dict::new();
        assert!(d.insert(&st, s(0), Value::Int(1)).unwrap().is_none());
        assert_eq!(opt_int(d.get(&st, &s(0))), Some(1));
        assert_eq!(d.len(), 1);
    }

    #[test]
    fn insertion_order_is_kept() {
        let st = strs();
        let mut d = Dict::new();
        for i in 0..5 {
            d.insert(&st, s(i), Value::Int(i as i64)).unwrap();
        }
        let order: Vec<&str> = d.keys().map(|k| key_str(&st, k)).collect();
        assert_eq!(order, ["a", "b", "c", "d", "e"]);
    }

    #[test]
    fn delete_then_reinsert_returns_to_original_position() {
        // Python 的行为：删了再插回同一个键，位置不变
        let st = strs();
        let mut d = Dict::new();
        for i in 0..3 {
            d.insert(&st, s(i), Value::Int(i as i64)).unwrap();
        }
        d.remove(&st, &s(1));
        d.insert(&st, s(1), Value::Int(99)).unwrap();
        let order: Vec<&str> = d.keys().map(|k| key_str(&st, k)).collect();
        assert_eq!(order, ["a", "b", "c"]);
        assert_eq!(opt_int(d.get(&st, &s(1))), Some(99));
    }

    #[test]
    fn missing_key_is_none() {
        let st = strs();
        let mut d = Dict::new();
        d.insert(&st, s(0), Value::None).unwrap();
        assert!(d.get(&st, &s(1)).is_none());
        assert!(d.contains(&st, &s(0)));
        assert!(!d.contains(&st, &s(1)));
    }

    #[test]
    fn int_and_bool_are_different_keys() {
        let st = strs();
        let mut d = Dict::new();
        d.insert(&st, Value::Int(1), Value::Int(10)).unwrap();
        d.insert(&st, Value::Bool(true), Value::Int(20)).unwrap();
        assert_eq!(d.len(), 2);
        assert_eq!(opt_int(d.get(&st, &Value::Int(1))), Some(10));
        assert_eq!(opt_int(d.get(&st, &Value::Bool(true))), Some(20));
    }

    #[test]
    fn float_key_is_rejected() {
        let st = strs();
        let mut d = Dict::new();
        assert!(matches!(
            d.insert(&st, Value::Float(1.0), Value::None),
            Err(DictError::BadKey)
        ));
    }

    #[test]
    fn grows_and_keeps_everything_reachable() {
        let st = strs();
        let mut d = Dict::new();
        for i in 0..5 {
            d.insert(&st, s(i), Value::Int(i as i64)).unwrap();
        }
        assert_eq!(d.len(), 5);
        for i in 0..5 {
            assert_eq!(opt_int(d.get(&st, &s(i))), Some(i as i64), "key {i} went missing");
        }
    }

    #[test]
    fn many_deletes_do_not_lose_live_entries() {
        let st = strs();
        let mut d = Dict::new();
        for i in 0..8 {
            d.insert(&st, s(i), Value::Int(i as i64)).unwrap();
        }
        // 删掉偶数键
        for i in (0..8).step_by(2) {
            assert_eq!(d.remove(&st, &s(i)).as_ref().map(int), Some(i as i64));
        }
        assert_eq!(d.len(), 4);
        for i in 0..8 {
            if i % 2 == 1 {
                assert_eq!(opt_int(d.get(&st, &s(i))), Some(i as i64), "key {i} went missing");
            } else {
                assert!(d.get(&st, &s(i)).is_none());
            }
        }
    }

    #[test]
    fn overwrite_returns_old_value() {
        let st = strs();
        let mut d = Dict::new();
        d.insert(&st, s(0), Value::Int(1)).unwrap();
        let old = d.insert(&st, s(0), Value::Int(2)).unwrap();
        assert_eq!(old.as_ref().map(int), Some(1));
        assert_eq!(d.len(), 1);
        assert_eq!(opt_int(d.get(&st, &s(0))), Some(2));
    }
}
