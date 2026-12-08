//! 宿主类型重名：宏之间看不见彼此，只能在 `ExternalSymbols` 这一层撞上。
//!
//! 两个平级 `#[rua::module]` 各自导出 `P` 时 proc macro 谁都不知道对方，
//! 后声明的会静默覆盖前一个的字段表；脚本里于是报"`struct P` 没有字段 `x`"，
//! 完全指不到真正的病灶。这里赌的是**声明期就停**。

#![allow(dead_code)]

use rua::ExternalSymbols;

#[rua::module(name = "a")]
mod a {
    #[rua::ty]
    pub struct P {
        pub x: i64,
    }
}

#[rua::module(name = "b")]
mod b {
    #[rua::ty]
    pub struct P {
        pub y: i64,
    }
}

#[test]
#[should_panic(expected = "宿主导出重名")]
fn two_modules_exporting_the_same_type_name_stop_at_declare() {
    let mut ext = ExternalSymbols::default();
    __rua_a_declare(&mut ext);
    __rua_b_declare(&mut ext);
}

#[test]
#[should_panic(expected = "宿主导出重名")]
fn a_root_type_and_a_module_type_with_the_same_name_stop_at_declare() {
    let mut ext = ExternalSymbols::default();
    ext.declare_struct("P", &[("x", "int")]);
    __rua_a_declare(&mut ext);
}

#[test]
fn distinct_names_are_fine() {
    let mut ext = ExternalSymbols::default();
    __rua_a_declare(&mut ext);
    assert!(ext.structs.contains_key("P"));
}
