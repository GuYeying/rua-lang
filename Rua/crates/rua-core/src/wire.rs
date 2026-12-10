//! 跨线程 / 跨 `Vm` 的值表示（ADR-065）。
//!
//! 为什么需要它：`Value` 里的 `Str` / `Array` / `Dict` / `Object` 载荷是 `GcRef`，
//! 而 `GcRef` 索引的是**某一个 `Vm` 自己的 handle 表**。把 `Value` 递给另一个
//! `Vm`，解引用只会读到那边同下标的另一个对象（或越界）。所以跨线程不能传
//! `Value`，要传一份与堆无关的中间形态。
//!
//! 这份中间形态刻意做得很窄：**只有可深拷的纯数据**。
//!
//! | Rua 值 | `Wire` |
//! | --- | --- |
//! | `int` / `float` / `bool` / `None` | 同名变体 |
//! | `string` | `Str(String)`，整段拷贝 |
//! | `array<T>` | `Array(Vec<Wire>)` |
//! | `dict<K, V>` | `Dict(Vec<(Wire, Wire)>)`，保持插入顺序 |
//!
//! `object` / `function` / `type` / `future` 进不来：前两者的语义挂在创建它们的
//! `Vm` 上（方法表、`FuncRef` 的函数下标），后两者在 v1 根本没有跨线程的形态。
//! 拒绝发生在**转换那一刻**，不是等 worker 崩在一半。
//!
//! `Wire` 是 `Send + 'static` 且不含任何句柄，所以它也是将来异步 `Future`
//! 结果回传的同一个载体 —— 两条能力共用一个边界，不各写一套。

/// 最大嵌套层数。
///
/// 超过就报错而不是继续递归：脚本侧完全可能造出很深的链（自引用造不出环，
/// 但 10 万层的嵌套足够把栈打穿）。256 层对真实数据足够深，正常数据到不了。
pub const MAX_DEPTH: u32 = 256;

/// 一个与堆无关的值。
///
/// `PartialEq` 是为了让测试能直接比，而不是先转成字符串再比 —— 后者会把
/// `1` 和 `"1"` 判成相等。
#[derive(Clone, Debug, PartialEq)]
pub enum Wire {
    None,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Array(Vec<Wire>),
    /// 字典。`Vec` 而不是 `HashMap`：脚本看见的是插入顺序，拷贝不能把它打乱，
    /// 而且键可能是 `float`（`NaN` 做键的哈希语义不值得在边界上重新发明）。
    Dict(Vec<(Wire, Wire)>),
}

impl Wire {
    /// 类型名，只用于错误文案。
    pub fn type_name(&self) -> &'static str {
        match self {
            Wire::None => "None",
            Wire::Bool(_) => "bool",
            Wire::Int(_) => "int",
            Wire::Float(_) => "float",
            Wire::Str(_) => "string",
            Wire::Array(_) => "array",
            Wire::Dict(_) => "dict",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_is_send_and_static() {
        fn assert_send_static<T: Send + 'static>() {}
        assert_send_static::<Wire>();
    }

    #[test]
    fn dict_keeps_insertion_order() {
        let w = Wire::Dict(vec![
            (Wire::Str("b".into()), Wire::Int(2)),
            (Wire::Str("a".into()), Wire::Int(1)),
        ]);
        match &w {
            Wire::Dict(pairs) => {
                assert_eq!(pairs[0].0, Wire::Str("b".into()));
                assert_eq!(pairs[1].0, Wire::Str("a".into()));
            }
            _ => panic!("unexpected shape"),
        }
    }
}
