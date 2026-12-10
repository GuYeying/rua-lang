# 三步跑起来

> [English](../embed_quickstart.html)

```rust
use std::sync::Arc;

use rua::core::MemoryLoader;
use rua::{analyze_source, Compiler, Unit, Vm};

const SRC: &str = r#"
fn main() -> int {
    40 + 2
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

    // 2. 编译：AST -> 字节码
    let unit: Arc<Unit> = Compiler::new(Box::new(MemoryLoader::new(Vec::new())))
        .compile(&program)
        .expect("编译失败");

    // 3. 运行
    let mut vm = Vm::new();
    let out = vm.call(&unit, "main").expect("运行失败");
    println!("{}", vm.display_value(&out));
}
```

输出：

```text
42
```

`cargo run -p rua --example embed` 跑的就是这套，另外还演示了带参数的调用和指令计数：

```text
main() = 42
add(1, 2) = 3
executed 11 instruction(s)
```

## 每一步失败怎么办

- `program.is_clean()` 为假：**不要**继续编译。`Compiler::compile` 会接受带 error 的程序，但字节码可能是错的。
- `compile` 返回 `Err`：宿主函数没声明、模块找不到这类，消息里带位置。
- `vm.call` 返回 `Err`：运行时错误（越界、断言失败、宿主函数没注册）。