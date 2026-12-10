# 快速开始

> [English](../getting_started.html)

## 你需要什么

- 一个能编译 edition 2024 的 Rust 工具链（`rustc 1.85` 或更新）
- 不需要额外安装任何东西——编译器、虚拟机、CLI 都在同一个 workspace 里

```powershell
git clone https://github.com/GuYeying/rua-lang
cd rua-lang/Rua
cargo build -p rua-cli --release
```

产物是 `target/release/rua.exe`（Linux / macOS 上是 `rua`）。下面统一用 `rua` 指代它。

## 第一个程序

```rua
{{#include ../../examples/hello.rua}}
```

存成 `hello.rua`，然后：

```text
$> rua run hello.rua
Hello, Rua
```

和 Rust 不同，`main` 不是必须的——但**顶层不能写语句**。所有代码都在函数里，入口是 `fn main()`；`fn main` 可以带参数（给 `rua bench` 用），也可以有返回值（`rua run` 不打印它）。

## 六个子命令

| 命令 | 做什么 |
| --- | --- |
| `rua run <file>` | 编译并执行。选项：`--time` 打阶段耗时、`--profile` 打类型反馈点、`--no-check` 跳过静态错误、`--cache` 用 `ruac/` 编译缓存 |
| `rua check <file>` | 只做前端与静态检查，不执行 |
| `rua export <file> -o out.ruab` | 编译成字节码镜像，跑它不需要源码也不需要编译器 |
| `rua disasm <file>` | 反汇编看字节码 |
| `rua bench <file> --n 1000 --iters 10` | 反复跑，测编译与执行耗时 |
| `rua parse <file>` | 只解析，打 AST，用来排查语法问题 |

`.ruab` 是 Rua 的"编译产物"：`run` 既能吃 `.rua` 也能吃 `.ruab`，后者省掉编译阶段。要做成不暴露源码的分发形态，用它。

退出码的约定：`fn main() -> int` 的返回值，或者 `std.process.exit(n)` 显式退出；运行时错误给 `1`。

## 先看这两个示例

```powershell
rua run ..\book\src\examples\variables.rua
```

```rua
{{#include ../../examples/variables.rua}}
```

```text
$> rua run variables.rua
11
2
1
现在它是字符串了
1
[1, 2]
{"k": 1}
```

这段代码里有三个和 Rust 不一样的地方，下一章逐个展开：没有 `mut`、遮蔽会建新变量、推导出来的类型可以被后续赋值放宽。

更多的示例在仓库的 `Rua/examples/` 下，每个子目录有独立的 README。
