# 宿主 API

> [English](../embed_api.html)

## 分析

```rust
let program = rua::analyze_source(src);     // 单文件
program.is_clean();                         // 有没有 error（warning 不算）
program.diagnostics;                        // Vec<Diagnostic> { severity, message, span }
```

多文件用 `load_module_graph(...)`，走 `ModuleLoader` 实现（见[多模块](./embed_modules.md)）。

## 编译

```rust
let unit = Compiler::new(Box::new(loader)).compile(&program)?;
```

脚本要调宿主函数时，**编译前**把名字告诉编译器，否则调用点解析不到：

```rust
let cc = Compiler::new(Box::new(loader))
    .with_host("__host_twice", 1)      // 一个自由函数：名字 + 参数个数
    .with_hosts(HOSTS)                 // 整份清单
    .with_type_method("Point", "len"); // 一个类型方法
let unit = cc.compile_graph(&graph)?;
```

这是**双轨**：编译期声明 + 运行期注册，两边名字必须一致。

- 只在编译期声明、运行期没注册 → 运行时一句"宿主函数没有注册"
- 只在运行期注册、编译期没声明 → 编译期"未知的名字"

摩擦是刻意的：它让"脚本能碰到什么"是一份可审计的清单。

## 运行

```rust
vm.call(&unit, "main")?;                              // 按名字调用，无参
vm.run(&unit, idx, vec![Value::Int(1)])?;             // 按下标调用，带参
Vm::find(&unit, "add");                               // 名字 -> 下标
vm.steps();                                           // 累计执行指令数
vm.gc_runs();                                         // GC 跑了几轮
vm.display_value(&v);                                 // 按 print 的格式转成 string
```

## 注册宿主函数

```rust
vm.register("__host_twice", |vm: &mut Vm, args: &[Value]| {
    let n = args[0].as_int().unwrap_or(0);
    Ok(Value::Int(n * 2))
});
```

签名是 `Rc<dyn Fn(&mut Vm, &[Value]) -> Result<Value, RuaError>>`。这个 `Rc` 就是 `Vm` 不是 `Send` 的原因——**一个 `Vm` 只能在一个线程里待着**。

## 替换输出

`print` 写到一个 `OutputSink`，宿主可以换成日志、缓冲区或界面里的控制台。