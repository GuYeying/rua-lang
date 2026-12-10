//! 最小的宿主嵌入示例。
//!
//! 跑法：`cargo run -p rua --example embed`

use std::sync::Arc;

use rua::core::MemoryLoader;
use rua::{analyze_source, Compiler, Unit, Value, Vm};

const SRC: &str = r#"
fn add(a: int, b: int) -> int {
    a + b
}

fn main() -> int {
    add(20, 22)
}
"#;

fn main() {
    // 1. 分析：解析 + 模块图 + 类型推导 + 诊断
    let program = analyze_source(SRC);
    if !program.is_clean() {
        for d in &program.diagnostics {
            eprintln!("{}:{}: {}", d.span.line, d.span.col, d.message);
        }
        return;
    }

    // 2. 编译：AST -> 字节码。`MemoryLoader` 负责按模块名提供源码，
    //    单文件脚本给空 vec 就行。
    let unit: Arc<Unit> = Compiler::new(Box::new(MemoryLoader::new(Vec::new())))
        .compile(&program)
        .expect("compilation failed");

    // 3. 按名字调用无参函数
    let mut vm = Vm::new();
    let out = vm.call(&unit, "main").expect("run failed");
    match out {
        Value::Int(n) => println!("main() = {n}"),
        other => println!("main() = {}", vm.display_value(&other)),
    }

    // 4. 按函数下标调用、传参数
    let idx = Vm::find(&unit, "add").expect("cannot find `add`");
    let out = vm
        .run(&unit, idx, vec![Value::Int(1), Value::Int(2)])
        .expect("run failed");
    println!("add(1, 2) = {}", vm.display_value(&out));

    println!("executed {} instruction(s)", vm.steps());
}
