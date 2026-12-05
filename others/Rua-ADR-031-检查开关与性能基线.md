# ADR-031：静态检查可关闭，以及一条性能基线（对比 CPython 3.13）

- 状态：已实施
- 日期：2026-12-05
- 关联：ADR-028（模块图 / `std` 注入）、ADR-029（`?` 只管 `None`）、ADR-030（推导与 `any` 的空性）

## 1. 问题

两个问题，第二个才是真问题：

1. 静态检查能不能关？
2. 关掉之后快多少？和 Python 比，Rua 现在处在什么位置？

第一个问题必须先把「静态检查」拆成两条链，否则会得出错误结论：

| 链 | 产物 | emit 需要吗 |
| --- | --- | --- |
| 类型推导 `Infer` | `TypeTable`（`FnTypes` / `LocalTy` / `type_meta`） | **需要** |
| 诊断生成 | `Vec<Diagnostic>`（文案、span、notes） | 不需要 |

`emit.rs` 靠 `TypeTable` 决定 `int` 能不能提升成 `float`、字段的函数类型、`type_meta` 要不要写进 descriptor。**把它关掉，字节码就变了** —— 那不是"同一程序的两种跑法"，而是两个程序。所以：

> 能关的只有诊断，不能关的是推导。

## 2. 决策

### 2.1 库层

```rust
pub struct LoadOptions { pub check: bool }   // 默认 true

pub fn load_opts(entry, loader, globals, opts) -> ModuleGraph
```

`check = false` 时做两件事：

1. **只丢分析期诊断**（`analyze_all` 里逐模块 `split_off` 后 `retain`）。语法错误、找不到模块、初始化环这些**加载期**诊断原样保留 —— 半截 AST 送去 emit 只会得到更难看的崩溃。
2. **跳过 `check_cross_module_impls()`**：图里唯一的 O(n²) 扫描，关检查时它报出来也没人看。

warning 一律保留（不影响代码生成）。

### 2.2 CLI

- `rua run --no-check`：静态错误不再阻断执行。`rua check` 拒绝这个参数 —— 关掉检查再声称"通过"是自欺。
- `rua run/bench --time`：stub / graph+analyze / emit 三段耗时打到 stderr。
- `RUA_TRACE_TIME=1`：`graph.rs` 内部再拆 parse / 符号收集 / 类型推导（开发者用，默认零输出）。

### 2.3 顺手修掉一处双倍分析

`Loader::visit` 里原本调 `analyze_parts` 只为拿 `Symbols`，整条推导链的结果原样丢掉，`analyze_all` 之后还会再跑一遍。新增 `symbols_only(module, external) -> Symbols` 顶替，`LoadedModule.types` 先给空表，等 `analyze_all` 覆盖。

## 3. 测量方法

- 机器：Windows 11 / PowerShell 7.6.4；Rust 1.97.1，`--release`。
- Rua 纯执行：`rua bench <file> --iters 9`，跑 3 个进程取中位。
- Python 纯执行：脚本内 `time.perf_counter()`，7 次取中位。
- 进程总时间：`Measure-Command` 包住整条命令，7 次取中位（含启动与编译）。
- 三段负载：算术循环（`while` + `%` + 分支，1e6 次）、数组（`push` + 下标读，2e5 次）、递归（`fib(25)`）。
- Python：CPython **3.13.18**（这是当前最快的 CPython 系列）。

## 4. 前端分阶段（6004 行单文件，600 个函数）

| 阶段 | check on | check off | 占前端 |
| --- | --- | --- | --- |
| 解析 | 11.6 ms | 11.6 ms | 8% |
| 符号收集 | 1.0 ms | 1.0 ms | 0.7% |
| 类型推导 + 诊断 | 5.8 ms | 4.8 ms | 4% |
| 字节码生成 | 129 ms | 133 ms | **88%** |
| `.ruai` | 0.18 ms | 0.18 ms | — |
| 合计 | ≈147 ms | ≈150 ms | |

15 行小脚本：parse 0.24 ms / 符号 0.06 / 推导 0.19 / emit 0.15，`--time` 报 `graph+analyze 0.8–1.1 ms`。

**两条结论：**

1. **诊断为 0.7% 的量级**（6000 行 1 ms、小脚本微秒级）。"静态检查慢"这个担心不成立 —— 检查本身几乎不要钱。
2. **前端真正的瓶颈是 emit**：6000 行 129 ms，约 21 µs/行。这与静态检查无关，是 emitter 自己的分配/克隆问题，是下一个该剖析的地方（本 ADR 不动它）。

`--no-check` 省不到时间（±5% 噪声内），这符合预期：它省掉的是"诊断字符串 + 一次 O(n²) 扫描"，不是推导。

## 5. 与 CPython 3.13 的对比

### 5.1 纯执行（不含启动、不含编译）

| 负载 | Rua | CPython 3.13.18 | 比值 |
| --- | --- | --- | --- |
| 算术循环 1e6 | **72.9 ms** | 83.9 ms | 0.87× |
| 数组 push+下标 2e5 | **27.2 ms** | 28.4 ms | 0.96× |
| 递归 fib(25) | 15.6 ms | **10.8 ms** | 1.44× |

### 5.2 进程总时间（含启动与编译）

| 负载 | `rua run` | `rua run --no-check` | `python x.py` |
| --- | --- | --- | --- |
| 算术循环 | 118 ms | 122 ms | 286 ms |
| 数组 | 74 ms | 71 ms | 222 ms |
| 递归 fib(25) | 61 ms | 62 ms | 209 ms |

启动基线：`rua`（打帮助就退出）47.7 ms，`python -c pass` 250.9 ms。

`rua run` 的 118 ms ≈ 启动 48 ms + 编译 <1 ms + 执行 73 ms，和分项吻合。

## 6. 怎么读这组数

1. **短脚本场景 Rua 全面领先，靠的是启动**（48 ms vs 251 ms，5 倍）。这是"嵌入式脚本"这个定位最在意的一项，比峰值吞吐更重要。
2. **稳态执行上和 CPython 3.13 打平**（算术 0.87×、数组 0.96×）。对一个零依赖、纯 `match` 分发的 8 字节定长指令 VM 来说，这个结果是合理的：CPython 3.13 有专门的自适应特化，而 Rua 的 `Op` 分发还没做超指令。
3. **递归慢 44%** 是最明确的一处欠账：`fib(25)` 是纯调用开销，指向帧分配 / 参数搬运 / `find` 缓存。要优化就优化这里，收益可测。
4. **`--no-check` 不是提速开关**，它是**解耦开关**：让"静态错误"从"编译失败"降级成"运行时可能出错"。典型用途是脚本调试（先跑起来看行为）、以及宿主嵌入了带已知类型告警的旧代码。

## 7. 实现位置

- `crates/rua-analysis/src/graph.rs`：`LoadOptions` / `load_opts`；`Loader { opts, parse_ns, collect_ns, analyze_ns }`；`symbols_only` 调用点；分析期诊断过滤；`RUA_TRACE_TIME` 输出。
- `crates/rua-analysis/src/lib.rs`：`symbols_only()`；`pub use graph::{LoadOptions, load_opts as load_module_graph_opts}`。
- `crates/rua/src/lib.rs`：门面导出。
- `crates/rua-cli/src/main.rs`：`Invocation { no_check, time }`、`parse_args` 两个新分支、`build()` 分阶段计时、`check()` 拒绝 `--no-check`、帮助文本。
- 测试：`crates/rua-analysis/tests/graph.rs` 三条 —— `no_check_drops_errors_but_keeps_the_graph`、`no_check_still_fills_the_type_table`、`no_check_keeps_syntax_errors`。总数 381 → **384**。

## 8. 遗留

- **emit 21 µs/行**过高，值得单独剖析（疑似 `String` 与 descriptor 的克隆、`Instr` 反复 push 的扩容）。
- **`check` 子命令加载两次图**（一次 `report`、一次 `build`），可合并成一次；当前 6000 行文件要多花 ~18 ms。
- `symbols_only` 只做 `collect` + `Result` 注入，没有跑 `check_alias_cycles` / `check_import_conflicts` 那几步 —— 它们只产诊断不改符号，所以是安全的；但若将来有一步开始改符号表，这里必须同步。