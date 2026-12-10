# Three Steps to Running

> [中文版](./zh/embed_quickstart.html)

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
    // 1. analyze: parse + module graph + type inference + diagnostics
    let program = analyze_source(SRC);
    if !program.is_clean() {
        for d in &program.diagnostics {
            eprintln!("{}:{}: {}", d.span.line, d.span.col, d.message);
        }
        return;
    }

    // 2. compile: AST -> bytecode
    let unit: Arc<Unit> = Compiler::new(Box::new(MemoryLoader::new(Vec::new())))
        .compile(&program)
        .expect("compilation failed");

    // 3. run
    let mut vm = Vm::new();
    let out = vm.call(&unit, "main").expect("run failed");
    println!("{}", vm.display_value(&out));
}
```

Output:

```text
42
```

`cargo run -p rua --example embed` runs exactly this, and additionally demonstrates a call with arguments plus an instruction count:

```text
main() = 42
add(1, 2) = 3
executed 11 instruction(s)
```

## What to do when a step fails

- `program.is_clean()` is false: **do not** compile anyway. `Compiler::compile` will accept a program with errors, but the bytecode may be wrong.
- `compile` returns `Err`: an undeclared host function, a missing module. The message carries a position.
- `vm.call` returns `Err`: a runtime error (out of bounds, failed assertion, unregistered host function).
