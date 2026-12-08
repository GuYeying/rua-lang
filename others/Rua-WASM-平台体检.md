# WASM 平台体检

> 时点：ADR-044 之后、`.ruab` 镜像（ADR-045）落地当天。
> 目的：在动手做 JIT / AOT 之前，先回答"wasm 平台现在到底走到哪一步"。
> 结论先说：**基座是通的，而且是"零改动就能跑"的那种通。** 真障碍只剩三条，
> 全部在"宿主胶水"层，不在语言内核。

---

## 1. 硬证据

### 1.1 编译

`wasm32-unknown-unknown` 目标已装。整条依赖链**零外部 crate**（`rua-core` /
`rua-bytecode` / `rua-syntax` / `rua-analysis` / `rua-compile` / `rua-vm` /
`rua-std` 的 `[dependencies]` 里除了彼此什么都没有），所以没有"某个 crate 不支持
wasm"这类事。实测四种组合全部通过：

```text
cargo build --target wasm32-unknown-unknown -p rua --no-default-features   ✅ 6.8s
cargo build --target wasm32-unknown-unknown -p rua                        ✅ 1.8s（含 dynamic-module + std-time）
cargo build --target wasm32-unknown-unknown -p rua --features io           ✅ 2.0s
```

一行源码都没改。

### 1.2 真跑

搭了一个 60 行的临时宿主（`cdylib`，导出 `buf()` / `run(len)` / `out_ptr()`
/ `out_len()`），在 node 22 里 `WebAssembly.instantiate` 后直接跑 `.rua` 源码：

```text
probe.rua（20 万轮整数循环 + fib(20)，带 std）
  原生 rua.exe run：   ~62 ms（含进程启动与编译）
  wasm（node，仅编译+执行）：  53 ms
  → 数值 39999806765 与原生逐个相同

probe2.rua（print + "abc".len()）
  → 输出 "hello from wasm" / "3"，exit 0
```

**说明**：这 53 ms 里还包含了词法、语法、分析、emit 全流程——WASM 下并没有
"数量级损失"，`wasm32` 的 32 位地址空间在这个负载上也看不出影响。

### 1.3 体积

| 构建 | 体积 |
| --- | --- |
| 整个前端 + 后端 + std，`opt-level="s"`，`panic=abort` | **846 KB** |
| 其中"打印 + 字符串方法"（`rua-std`）带来的增量 | 87 KB（759 → 846） |

846 KB 是"把编译器也塞进 wasm"的代价。**只带 VM 不带编译器会小得多**——这正是
`.ruab`（ADR-045）的直接收益：WASM 宿主可以 `decode(&bytes)` 拿产物，
`rua-syntax` / `rua-analysis` / `rua-compile` 三个 crate 整个不进二进制。

---

## 2. 现有的三个有利条件（本来就对）

1. **输出是一个口子**：`Vm::set_output(FnMut(&str))`。WASM 宿主把它接到
   `console.log` / 一个 JS 回调，`print` 就出去了，不需要 `std::io`。
2. **能力是 feature，不是默认**：`rua-std` 的 `std-time` / `io` 默认关。
   `no-default-features` 下脚本碰不到时钟和文件。（原来的 `ffi` feature 已随
   运行期 C ABI 删除，见 ADR-077。）
3. **产物与宿主解耦**：`Unit::hosts` 存**名字**，实现挂在 `Vm` 上。
   同一个 `.ruab` 在原生和 WASM 上各挂各的实现，产物不用重编。

---

## 3. 真障碍（三条，都在胶水层）

| # | 障碍 | 性质 | 处理 |
| --- | --- | --- | --- |
| 1 | `std::time::{Instant, SystemTime}` 在 `wasm32-unknown-unknown` 上**编译过、运行 panic** | 能力错配 | WASM 构建关掉 `std-time`；网页里要时间就注入宿主函数（`web-time` 之类），或者等 `wasm32-wasip1`（那里 `std` 有时间） |
| 2 | `std::fs`（`FsLoader`、`std.io`）在 `wasm32-unknown-unknown` 上同样是"编译过、运行失败" | 能力错配 | 用 `MemoryLoader` + 内存里的源码，或直接用 `.ruab` 走 `image::decode`——**`FsLoader` 根本不用进 wasm** |
| 3 | 没有正式的 `rua-wasm` crate（只有我这次的临时探针） | 缺胶水 | 一行 `cdylib` + 4 个导出函数 + 一个 `.d.ts`，约 100 行；建议排在 S2 之后、JIT 之前 |

顺带两条"要注意但不用现在做"：

- **`Dynamic module`**：`dynamic-module` 打开时 `std.module` 会通过
  `ModuleCompiler` 在运行期编译源码。WASM 下要么关掉它，要么让它只认内存里的
  源码（现在 `FsLoader` 路径会撞障碍 2）。
- **栈深**：`wasm32` 默认 1 MB 栈，`fib(22)` 这类递归没问题，但 Rua 的
  `nest_floor` 重入（`run_nested` 用在 `map`/`filter`/`sort`/`fmt`）会在
  宿主栈上再叠一层。上 WASM 前应该让 `nest_floor` 的上限跟目标平台栈大小挂钩，
  不要沿用开发机的假设。

---

## 4. 对 JIT / AOT 路线的影响

**WASM 是 AOT 的替代品，不是 AOT 的目标。** 三条推论：

1. 既然 wasm 已经能跑解释器，**"wasm 平台"不需要等 AOT**。先把 `.ruab` +
   `rua-wasm` 做掉，wasm 平台的"能跑"就交付了，性能再靠 JIT（原生）和 wasm
   运行时自身的优化去补。
2. 如果将来真的要为 wasm 生成代码，那是"**把 Rua 编译成 wasm**"（另一种后端），
   和 Cranelift 出 `.o` 是并列的两条腿，共用同一套从 `Unit` 下降的前端。
   Cranelift 自己也能出 wasm（`cranelift-wasm` 是反方向），这条路要另起，不占用
   S3/S4 的预算。
3. **`Unit` 必须是唯一的中间产物**：原生 JIT、原生 AOT、wasm 三条后端都从它下降，
   否则三条语义会漂。这条和 `Rua-AOT-与解释器一致性.md` 的硬约束是同一条。

---

## 5. 未验证

- 浏览器里的真实集成（本次只在 node 里跑，没有 DOM、没有 `wasm-bindgen`、
  没有测内存增长曲线）
- `wasm32-wasip1` / `wasm32-wasip2`（`wasmtime` 本机未装，未跑）
- 大内存 / 长跑（GC 在 32 位地址空间下的阈值行为没测）
- 启动时间拆分（实例化 + 编译 + 执行各占多少）

---

## 6. 后续：正式落地（2026-12-08）

这份报告是"能不能跑"的体检，落地在 `crates/rua-wasm`。落地时对上面的结论有两条
修正，都记在这儿而不改原文：

1. **§3 说"三条真障碍全在胶水层"，漏了一条在内核**：`rua-analysis/src/graph.rs`
   的分项计时（`parse_ns` / `collect_ns` / `analyze_ns`）也用 `Instant::now()`，
   在 wasm 上第一次 `rua_run` 就 `unreachable`。它是内核 crate、没有合适的
   feature 可关，已改成 `Clock`（非 wasm 真计时 / wasm 恒 0，编译期决定）。
2. **`std::time` 这条的修法不是"注入宿主函数"**：`rua` 的 `std-time` feature
   关掉之后 `use std::time` 是"模块未找到"的编译错误，比运行 panic 好——能力
   缺席就该在编译期说清楚，而不是留个能编过的坑。

另外补了两件报告里没提、但宿主一定会撞的：`Vm::set_output` 的回调不含换行；
`.ruab` 镜像的入口名是 `<crate>::main`（crate 名取自源文件名）。

体积（`opt-level=3` + thin LTO）：带前端 1198 KB / 仅镜像 437 KB。