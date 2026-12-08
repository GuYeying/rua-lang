//! AOT 的"支持面"必须跟着字节码一起长。
//!
//! 这张表（`rua_codegen::supported`）是**白名单**：函数体里只要有一条指令不在
//! 里面，**整个函数**都不编机器码，悄悄退回解释器 —— 输出还是对的，只是慢。
//! 这正是 `LoadField` 加进来时踩的坑：指令、VM、codegen arm、镜像校验全改完、
//! 解释器测试全绿，AOT 侧 `dot` 却从 47ms 变成 174ms，因为白名单漏了一行。
//! `StoreField` 是同一张表的第二次机会。
//!
//! 所以这里不测"字段读写算得对"（那是 `rua/tests/static_fields.rs` 与 `fuzz.rs`
//! 的事），只测一件容易反复忘的事：**新指令在支持面里，且含它的函数真的能编**。

use rua::core::MemoryLoader;
use rua::{Compiler, Op};

/// 一个带字段读写的探针：`probe` 里有循环 + 字段读 + 字段写 + 算术，
/// 内联占比够，所以它能不能编只取决于支持面里有没有 `LoadField` / `StoreField`。
const FIELD_PROBE: &str = "\
struct Vec2 {
    x: float,
    y: float,
}

fn probe(n: int) -> float {
    let p = Vec2 { x: 1.5, y: 2.5 };
    let q = Vec2 { x: 3.0, y: 4.0 };
    let acc = 0.0;
    let i = 0;
    while i < n {
        p.x = p.x + 1.0;
        acc = acc + p.x * q.x + p.y * q.y;
        i = i + 1;
    }
    acc
}

fn main() {
    print(probe(1000));
}
";

fn unit_of(src: &str) -> std::sync::Arc<rua::Unit> {
    let program = rua::analyze_source(src);
    assert!(
        program.is_clean(),
        "分析阶段不该有错：{:?}",
        program
            .diagnostics
            .iter()
            .map(|d| d.message.clone())
            .collect::<Vec<_>>()
    );
    Compiler::new(Box::new(MemoryLoader::new(Vec::new())))
        .compile(&program)
        .unwrap_or_else(|e| panic!("编译失败：{}", e.message))
}

fn index_of(unit: &rua::Unit, func: &str) -> usize {
    unit.functions
        .iter()
        .position(|f| f.name == func)
        .unwrap_or_else(|| panic!("没有函数 `{func}`"))
}

#[test]
fn load_field_is_in_the_supported_surface() {
    assert!(
        rua_codegen::supported(Op::LoadField),
        "`LoadField` 不在 AOT 支持面里：含字段读的函数会整个退回解释器，\
         症状是输出正确但慢好几倍，非常难注意到"
    );
    assert!(
        rua_codegen::supported(Op::StoreField),
        "`StoreField` 同理 —— 漏了它的症状和漏 `LoadField` 一模一样"
    );
}

/// 上半张：`probe` 里确实有 `LoadField` 和 `StoreField`（不然支持面测了也白测）。
/// 下半张：它真的被判成"可编"。
#[test]
fn field_reading_probe_is_actually_compilable() {
    let unit = unit_of(FIELD_PROBE);
    let i = index_of(&unit, "probe");
    let code = &unit.functions[i].code;
    assert!(
        code.iter().any(|x| x.op == Op::LoadField),
        "探针里没有 `LoadField`，这条测试就没在测支持面"
    );
    assert!(
        code.iter().any(|x| x.op == Op::StoreField),
        "探针里没有 `StoreField`，写那一侧就没被覆盖"
    );
    assert!(
        rua_codegen::can_compile(&unit, i),
        "含 `LoadField` / `StoreField` 的探针应当能编成机器码"
    );
    assert!(
        rua_codegen::type_ok(&unit, i),
        "`type_ok` 也不该把带字段读写的函数排除在外"
    );
}
