//! 标准库的门面（ADR-037）。
//!
//! 实现搬到了 `rua-std`：那一层同时管"编进二进制的 `.rua` 源码"和"宿主函数
//! 实现"，`no_std` 宿主可以整层不要（`default-features = false`）。
//!
//! 这里只做转发，保持 `rua::StdLoader` 这个老名字可用。

pub use rua_std::StdLoader;
