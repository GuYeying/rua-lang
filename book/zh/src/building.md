# 构建与交付

> [English](../building.html)

## 两种产物

| 形态 | 命令 | 需要源码 | 需要编译器 |
| --- | --- | --- | --- |
| `.rua` 源码 | 直接 `run` | 是 | 是 |
| `.ruab` 字节码 | `rua export x.rua -o x.ruab` | 否 | 否 |

`.ruab` 是镜像：函数表、常量池、类型表打成一个文件。跑它不需要源码也不需要编译器——这是"不暴露源码的分发形态"。

## 编译缓存

`--cache` 用 `ruac/` 目录，但**不落盘持久化**——每次进程启动是空的。它的作用是同一次运行里重复加载同一模块时不重复编译。

## AOT

`rua-aot` 把字节码翻成 Rust 源码再交给 `rustc`。这是"我要一个不带 VM 的 exe"的路线。

代价是构建时间，收益是启动零预热、没有解释器开销。

## JIT

JIT 是**编译期特性开关**，不是运行期参数：

```powershell
cargo build -p rua-cli --release --features jit-hooks
```

打开之后 `run --profile` 能输出按命中次数排序的类型反馈点——用来判断"哪些调用点值得特化"。

## 平台

Windows / Linux / macOS 是主要目标；WASM 有 `rua-wasm` crate，能力受限（没有宿主函数注册，就没有 IO）。

## 发版清单

1. `cargo test --workspace` 全绿
2. `cargo build -p rua-cli --release`
3. 跑一遍 `book/src/examples/` 下所有示例，输出与文档一致
4. 打 tag，写 CHANGELOG

细节见 `doc/06-构建与交付.md`。