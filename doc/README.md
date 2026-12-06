# 文档索引

这是给**使用 Rua 的人**看的文档。改造编译器、看设计取舍的文档在 `others/` 目录（`Rua-完整设计文档.md`、`Rua-项目架构.md`、`Rua-ADR-*.md`）。

| 文档 | 什么时候看 |
| --- | --- |
| [01-快速开始](01-快速开始.md) | 第一次跑起来 |
| [02-语言教程](02-语言教程.md) | 学语法，按需查 |
| [03-与 Rust 的差异](03-与-Rust-的差异.md) | 从 Rust 过来，先看这篇能少踩一半坑 |
| [04-嵌入宿主](04-嵌入宿主.md) | 在自己的 Rust 程序里跑 Rua |
| [05-能力边界](05-能力边界.md) | 想知道"这个能不能做" |
| [06-构建与交付](06-构建与交付.md) | 要把脚本打成 exe、要发版 |

## 三个必须先知道的事实

1. **标准库是最小集**。宿主内建 `print` / `to_string` / `to_int` / `to_float` / `reflect::*`；`.rua` 标准库有 `math` / `string` / 容器方法（`len` / `substr` / `split` / `map` / `filter` / `sort` / `slice` 等）。**没有文件、网络、进程、时间**（`std-time` / `io` 是可选 feature）。
2. **没有泛型、继承、`async`、宏**。这不是"还没做"，是"不做"（`enum` 已有，见 ADR-028）。
3. **宿主函数要显式注册**。编译期 `Compiler::with_host(名字, 参数个数)`、运行期 `Vm::register(名字, 实现)`，两边名字对齐才能跑；漏了注册是运行期一句"宿主函数没有注册"，不是编译期失败。

这三点决定了 Rua 现在能干什么：**适合做纯计算**（算法、规则引擎、配置求值），不适合做需要 IO 的胶水脚本。

## 示例

`doc/examples/` 下有两个可以直接跑的：

```powershell
rua run doc\examples\hello.rua
rua run doc\examples\all.rua
```

更多的在 `Rua/examples/`，每个子目录有自己的 README。
