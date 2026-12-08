//! 一个**文件模块**里的一组绑定（外层是 `mod helper;`）。
//!
//! `#[rua::module]` 只能作用在**内联** `mod` 上 —— proc macro 拿到的是它标注的
//! 那一个 item，`mod x;` 的内容在另一个文件里，宏看不见，硬写只会生成一个空壳。
//!
//! 所以文件模块的标准写法就是这里的样子：**在文件里包一层内联 `mod`**，名字随意
//! （下面的 `hlp` 和文件名的 `helper` 不必相同）；上层的 `lib.rs` / `main.rs` 只负责
//! 把三样东西串起来 —— 注意那三个生成物在**文件模块的根**上，不在内联 `mod` 里：
//!
//! ```ignore
//! #[path = "…/helper.rs"] mod helper;
//! helper::__rua_hlp_declare(&mut ext);
//! helper::__rua_hlp_install(&mut vm);
//! let cc = cc.with_type_methods(helper::__RUA_METHODS_HLP);
//! ```

#[rua::module(name = "hlp")]
pub mod hlp {
    #[rua::func]
    pub fn triple(x: i64) -> i64 {
        x * 3
    }
}
