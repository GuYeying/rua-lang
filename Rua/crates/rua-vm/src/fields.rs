//! 对象字段的存储。
//!
//! `Object` 原来把字段放在一块单独的 `Vec<Value>` 里。这个形状有两个代价：
//!
//! 1. **每个对象一次额外分配**。3 字段的 `struct P { hp, mp, alive }` 也是
//!    一次 `malloc`，20 万个对象就是 20 万次分配、20 万块独立的堆内存。
//! 2. **每读一个字段一次指针追踪**。`ps.map(|p| p.hp)` 要访问 20 万个对象的
//!    `fields[0]`，而每块字段缓冲都在堆上各自的位置 —— 顺着数组走，指针却在
//!    堆里乱跳，几乎每个元素都是 cache miss。
//!
//! 实测（`examples/bench_layout.rs`，20 万元素，只读 `fields[0]`，不含任何
//! 调用开销）：堆上 12.8 ns/元素，内联 5.5 ns/元素。差的那 7.3 ns 全是
//! "追一次指针"，跟指令数无关。
//!
//! 所以字段数不超过 [`INLINE_FIELDS`] 的对象把字段**内联**在对象里 —— 对象
//! 在 arena 里是连续的，读字段就是顺着内存走。字段更多的对象照旧走堆：
//! 更大的内联上限只会让每个对象都变胖，而大 struct 本来就不适合内联。
//!
//! 对外仍然是一个 `&[Value]`（`Deref` / `DerefMut`），所以读、写、`.len()`、
//! `.iter()`、切片全部照旧 —— 换存储没有改变任何访问点的写法。

use std::ops::{Deref, DerefMut};

use rua_core::Value;

/// 多少个字段以内内联。
///
/// 4 是权衡：`Value` 是 16 字节，内联 4 个就是 64 字节，加上长度和判别位，
/// 一个对象约 96 字节；再往上（6 个）对象就 120 字节，对小 struct 是浪费。
/// 游戏里 `{ hp, mp, alive, team }` 这种是最常见的一档。
pub(crate) const INLINE_FIELDS: usize = 4;

/// 一个对象的字段表。
pub(crate) enum Fields {
    /// 字段少，直接放在对象里。
    Inline { len: u8, buf: [Value; INLINE_FIELDS] },
    /// 字段多，照旧一块堆缓冲。
    Heap(Vec<Value>),
}

impl Fields {
    /// 按长度选形状。构造时一次性决定，之后长度不变（struct 的字段数由
    /// descriptor 定，运行期不会长出来）。
    pub(crate) fn new(vec: Vec<Value>) -> Fields {
        if vec.len() <= INLINE_FIELDS {
            let mut buf = [Value::NONE, Value::NONE, Value::NONE, Value::NONE];
            let len = vec.len();
            for (dst, v) in buf.iter_mut().zip(vec) {
                *dst = v;
            }
            Fields::Inline {
                len: len as u8,
                buf,
            }
        } else {
            Fields::Heap(vec)
        }
    }
}

impl Deref for Fields {
    type Target = [Value];

    fn deref(&self) -> &[Value] {
        match self {
            Fields::Inline { len, buf } => &buf[..*len as usize],
            Fields::Heap(v) => v,
        }
    }
}

impl DerefMut for Fields {
    fn deref_mut(&mut self) -> &mut [Value] {
        match self {
            Fields::Inline { len, buf } => &mut buf[..*len as usize],
            Fields::Heap(v) => v,
        }
    }
}

impl From<Vec<Value>> for Fields {
    fn from(v: Vec<Value>) -> Fields {
        Fields::new(v)
    }
}

impl Clone for Fields {
    fn clone(&self) -> Fields {
        Fields::new(self.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ints(n: usize) -> Vec<Value> {
        (0..n).map(|i| Value::Int(i as i64)).collect()
    }

    #[test]
    fn inline_and_heap_see_the_same_slice() {
        for n in 0..=INLINE_FIELDS + 2 {
            let f = Fields::new(ints(n));
            assert_eq!(f.len(), n, "len for {n}");
            for i in 0..n {
                assert!(matches!(f[i], Value::Int(k) if k == i as i64), "{n} 的第 {i} 个");
            }
            let inline = matches!(f, Fields::Inline { .. });
            assert_eq!(inline, n <= INLINE_FIELDS, "{n} 个字段该不该内联");
        }
    }

    #[test]
    fn write_through_deref_mut_lands_in_the_right_slot() {
        let mut f = Fields::new(ints(3));
        f[1] = Value::Int(99);
        assert!(matches!(f[1], Value::Int(99)));
        assert!(matches!(f[0], Value::Int(0)));
    }
}