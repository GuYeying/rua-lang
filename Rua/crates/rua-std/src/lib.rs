//! 标准库绑定：math / time / reflect / ffi。
//!
//! 与宿主绑定模块走**同一条注册通道**，没有特权。`std.module` 与 `std.gc` 不在这里
//! （要改 VM 内部状态，内建在 `rua-vm`）。
//!
//! 原则：内建类型的方法挂在 descriptor 上（`"abc".len()`），模块只放自由函数。

/// 把标准库注册进宿主提供的注册表。M4 落地。
pub fn register() {}
