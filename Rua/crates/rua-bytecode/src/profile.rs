//! 类型反馈槽（`feature = "jit-hooks"`）。
//!
//! 解释器**只写不读**，JIT 起来之后才读这张表做类型特化（ADR-004 §10.1）。
//! 它不占指令字：`Instr` 仍然是 8 字节，这张表是按 `ip` 索引的旁表。
//!
//! # 编码
//!
//! 一个槽 16 字节，够放"两个最常见的观察 + 多态程度"：
//!
//! | 字段 | 含义 |
//! | --- | --- |
//! | `counts[0]` | 主观察出现的次数 |
//! | `counts[1]` | 次观察出现的次数（仅算术/比较用） |
//! | `counts[2]` | 没进前两名的观察次数——多态程度的粗略度量 |
//! | `counts[3]` | 保留 |
//! | `target` | 算术/比较：`(combo2 << 16) \| combo1`，combo 是 `(左 kind << 8) \| 右 kind`；其余指令：观察到的 id |
//!
//! "id"按指令类别解释（ADR-005 §6）：`Call` 是函数下标，`GetFieldDyn` /
//! `SetFieldDyn` 是命中的字段槽号，`ArrayGet` / `DictGet` 是元素 kind。
//!
//! 只保留两个观察是刻意的：热点绝大多数是单态或双态，两格足够；更多形态
//! 应该由 JIT 自己转型（generic），而不是让旁表无限长大。

use rua_core::value::Kind;

/// 类型反馈槽。v1 只写不读。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProfileSlot {
    /// 观察计数，语义见模块文档。
    pub counts: [u32; 4],
    /// 观察到的组合 / 目标 id；`NONE_TARGET` 表示还没记到。
    pub target: u32,
}

impl ProfileSlot {
    pub const NONE_TARGET: u32 = u32::MAX;

    /// 算术 / 比较：记一对 `(左 kind, 右 kind)`，保留最常见的两组。
    ///
    /// 用 space-saving（两格都满就一起减一）而不是精确直方图：每轮只做几次
    /// 比较，不分配，热点计数照样能收敛到真正的多数。
    #[inline]
    pub fn note_pair(&mut self, ka: Kind, kb: Kind) {
        let combo = ((ka as u32) << 8) | kb as u32;
        let c0 = self.target & 0xffff;
        let c1 = self.target >> 16;
        if self.counts[0] > 0 && c0 == combo {
            self.counts[0] += 1;
            return;
        }
        if self.counts[1] > 0 && c1 == combo {
            self.counts[1] += 1;
            return;
        }
        if self.counts[0] == 0 {
            self.target = (self.target & 0xffff_0000) | combo;
            self.counts[0] = 1;
            return;
        }
        if self.counts[1] == 0 {
            self.target = (self.target & 0x0000_ffff) | (combo << 16);
            self.counts[1] = 1;
            return;
        }
        self.counts[0] -= 1;
        self.counts[1] -= 1;
        if self.counts[0] == 0 {
            self.target = (self.target & 0xffff_0000) | combo;
            self.counts[0] = 1;
        } else if self.counts[1] == 0 {
            self.target = (self.target & 0x0000_ffff) | (combo << 16);
            self.counts[1] = 1;
        } else {
            self.counts[2] += 1;
        }
    }

    /// 记一个"唯一目标"（函数下标 / 字段槽号 / 元素 kind）。
    ///
    /// 主目标一旦定下就不换（换标签会让历史样本失去意义），另出现的次数
    /// 记在 `counts[2]`。它超过主观察的一半就算多态，[`dominant`](Self::dominant)
    /// 返回 `None`。
    #[inline]
    pub fn note_id(&mut self, id: u32) {
        if self.counts[0] == 0 {
            self.target = id;
            self.counts[0] = 1;
            return;
        }
        if self.target == id {
            self.counts[0] += 1;
        } else {
            self.counts[2] += 1;
        }
    }

    /// 主观察（不是多态时才有）。JIT / 报表用。
    pub fn dominant(&self) -> Option<u32> {
        if self.counts[0] == 0 || self.counts[2] * 2 > self.counts[0] {
            return None;
        }
        Some(self.target)
    }

    /// 算术/比较的主观察解码成 `(左 kind, 右 kind)`。
    pub fn dominant_pair(&self) -> Option<(Kind, Kind)> {
        self.pair_at(0)
    }

    /// 第二常见的那一对（双态调用点靠它，不用丢信息）。
    pub fn second_pair(&self) -> Option<(Kind, Kind)> {
        self.pair_at(1)
    }

    fn pair_at(&self, which: usize) -> Option<(Kind, Kind)> {
        if self.counts[which] == 0 {
            return None;
        }
        let combo = if which == 0 {
            self.target & 0xffff
        } else {
            self.target >> 16
        };
        Some((
            Kind::from_u8((combo >> 8) as u8)?,
            Kind::from_u8((combo & 0xff) as u8)?,
        ))
    }

    /// 是否是空槽（该 ip 没有产生过观察）。
    pub fn is_empty(&self) -> bool {
        self.counts[0] == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monomorphic_pair_converges() {
        let mut s = ProfileSlot::default();
        for _ in 0..100 {
            s.note_pair(Kind::Int, Kind::Int);
        }
        assert_eq!(s.dominant_pair(), Some((Kind::Int, Kind::Int)));
        assert_eq!(s.counts[0], 100);
    }

    #[test]
    fn two_shapes_are_both_kept() {
        let mut s = ProfileSlot::default();
        for _ in 0..60 {
            s.note_pair(Kind::Int, Kind::Int);
        }
        for _ in 0..40 {
            s.note_pair(Kind::Str, Kind::Str);
        }
        // 两格都在，且都没有被衰减到 0
        assert!(s.counts[0] > 0 && s.counts[1] > 0);
    }

    #[test]
    fn stable_id_is_dominant() {
        let mut s = ProfileSlot::default();
        for _ in 0..50 {
            s.note_id(7);
        }
        assert_eq!(s.dominant(), Some(7));
    }

    #[test]
    fn alternating_ids_become_polymorphic() {
        let mut s = ProfileSlot::default();
        for i in 0..100 {
            s.note_id(i % 2);
        }
        assert_eq!(s.dominant(), None);
    }
}
