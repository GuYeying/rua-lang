//! 堆对象的占用表示。
//!
//! 这里**没有对象头**。早期设计是 `[GcHeader][字段区]`，`GcHeader` 里放
//! `ref_count` 与侵入式链表指针 —— 那是引用计数方案的形状，已经随 §7 的
//! 方案变更一起删掉了。
//!
//! 现在的表示：
//!
//! * 对象住在 `rua-vm` 的 `Arena<Object>` 里，`Object { desc, name, fields }`。
//! * 字段就是 `Vec<Value>`，按 `FieldDesc::offset` 索引 —— 不再有"字段区字节
//!   缓冲 + 手工偏移"，因为 `Value` 是 16 字节的 tagged enum，直接存更省心。
//! * 对象的身份是 `GcRef { index, generation }`，代际自增让旧引用自动失效。
//!
//! 保留这个模块是为了放下一步要来的东西：宿主句柄表（`Handle`，M4）。
