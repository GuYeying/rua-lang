# 把 Rua 放进 Rust 程序

> [English](../embed_setup.html)

整条流水线是三步：**分析 → 编译 → 运行**。

## 加依赖

```toml
[dependencies]
rua = { path = "path/to/rua/crates/rua" }
```

`rua` 是门面，已经 re-export 了 `syntax` / `analysis` / `bytecode` / `compile` / `vm` / `core`。一般不需要直接依赖其他 crate。

## 三个对象

| 对象 | 是什么 | 生命周期 |
| --- | --- | --- |
| `AnalyzedProgram` | 分析结果：AST + 模块图 + 诊断 | 编译完就能丢 |
| `Arc<Unit>` | 编译产物：函数表 + 常量池 + 类型表 | **可复用**，一份可以跑很多次 |
| `Vm` | 执行状态：栈、帧、GC 堆 | **有状态**，同一个可以反复跑 |

`Unit` 是 `Arc` 包的，意味着**编译一次、多线程共享**（每个线程一个 `Vm`，各自独立）。

这个划分决定了接入方式：

- 脚本频繁改 → 每次改完重新分析+编译，`Vm` 复用
- 脚本不变 → 编译一次，`Arc<Unit>` 存起来，每次调用换 `Vm` 或复用

## 完整示例

仓库里有可跑的版本：

```powershell
cd Rua
cargo run -p rua --example embed
```