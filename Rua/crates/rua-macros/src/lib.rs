//! 过程宏：把 Rust 函数导出成脚本可调用的绑定。
//!
//! 存在的唯一理由（设计文档 §5.2 / ADR-001 §5.2）：注册时声明的签名与运行时打标签
//! 必须由同一份声明生成，避免"声明与实现脱节"。
//!
//! v1 只支持 `#[rua::function]`；M4 前保持空实现（属性原样返回，不产生错误）。

//! Rua 的过程宏：把 Rust 函数导出成脚本可调用的函数。
//!
//! 现状（M1）：crate 已就位、属性宏已导出，但 `#[rua::function]` 是**原样返回 item** 的空实现。
//! 它的作用是先占住边界 —— 宿主可以提前写这个属性，等 M4 换成真实现时调用方不用改。
//!
//! M4 要生成三件套（来自同一份声明，见 ADR-001 §5.2）：
//! 1. 注册项：`(名字, 签名)` 进模块注册表；
//! 2. 类型标签：参数的 `TypeId`，供编译期检查与入口处校验；
//! 3. 包装函数：把 `&[Value]` 拆成 Rust 参数、调用原函数、把返回值装回 `Value`。

// Windows MSVC 下 proc-macro crate 会往 stderr 打链接器信息，噪音，屏蔽掉。
#![allow(linker_messages)]

use proc_macro::TokenStream;

/// `#[rua::function]`：注册一个宿主函数，脚本通过 `use` 调用。
#[proc_macro_attribute]
pub fn function(_attr: TokenStream, item: TokenStream) -> TokenStream {
    // M4：解析签名 → 生成注册项 + 包装函数。
    item
}
