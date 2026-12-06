# 基准

```
cargo build --release -p rua-cli
.\target\release\rua.exe bench bench\arith.rua --n 1000000 --iters 5
```

这里量的是**纯解释执行**。要量 JIT / AOT 之后的效果，看 `bench/aot/`（同一批负载多两栏：
AOT exe 与 CPython）。

脚本约定：`fn main(n: int) -> int`，`n` 是内层次数。CLI 只负责计时、预热一轮、
重复 `--iters` 轮，输出每轮耗时与指令数。`Vm::steps()` 是 VM 里已有的自增计数器，
所以指标是**实测指令数**，不是估算。

**必须用 release**。debug 构建慢 8 倍以上，CLI 会打印警告。

## 七个基准

| 文件 | 测什么 | 与别人的差 |
| --- | --- | --- |
| `arith.rua` | 纯算术 `while` 循环 | 基准基线：没有调用、没有对象、没有分配 |
| `call.rua` | 每轮一次 2 参数静态 `Call` | 减掉 `arith` 就是压帧 + 返回的单价 |
| `method.rua` | 每轮一次 `a.add(i)` | 减掉 `call` 就是一次字段读 + 一次隐式 arg0 传递 |
| `dyn.rua` | 每轮 3 次 `CallMethodDyn` | 减掉 `method` 就是运行期按名字查 descriptor 的钱 |
| `dict.rua` | 每轮一次 `d[k] = v` 插入 | 20 万键，真实经历扩容；测摊还后的插入成本 |
| `array.rua` | 每轮一次 `xs.push(i)` | 测 `Vec` 2 倍增长 + `ArrayPush` 的指令成本 |
| `gc.rua` | 每轮造一个立刻丢弃的 2 元素数组 | 测 GC 摊销 + `NewArray` 的真实分配成本 |

`dyn.rua` 里数组元素只剩"是个对象"，所以 `.get()` 编不成 `Call`，只能
`CallMethodDyn` —— 这条基准专门量这次查表。

## 当前数字

Windows 11 / 本机，`--n 1000000 --iters 5`，取 best：

| 基准 | ns/指令 | 指令/秒 | ns/次 |
| --- | --- | --- | --- |
| arith | 4.8 | 206 M/s | 102 |
| call | 5.8 | 173 M/s | 150 |
| method | 5.5 | 183 M/s | 136 |
| dyn | 5.8 | 173 M/s | 446 |
| dict (`--n 200000`) | 6.3 | 159 M/s | 120 |
| array (`--n 200000`) | 4.7 | 211 M/s | 71 |

`dict` 的 120 ns/次是**一次完整插入**：算哈希、探测、可能扩容、写两张表。
`array` 的 71 ns/次是一次 `push` 加循环骨架。两个都包含脚本自己的 6~8 条指令，
纯容器那部分大概各占一半。

怎么读：

* **5 ns/指令**是纯解释执行的下限区间。同样一台机器上 CPython 3.12 大约
  5–8 ns/指令，Lua 5.4 约 2–3 ns（它用 computed goto 与寄存器式字节码）。
  Rua 现在用 `match` 分发 + 每条指令一次 `Value` 的 clone，还没做任何特化。
* `call` 比 `arith` 每指令贵 1 ns：一次 `Call` 的压帧、返回、清槽摊到指令数上。
  看起来贵，是因为 `call.rua` 的循环体比 `arith.rua` 短，调用占比高。
* `method` 比 `call` 便宜，纯属两个脚本的循环体指令数不同 —— **不要横向比 ns/次**，
  只有 ns/指令可比。
* `dyn` 的 ns/指令与 `call` 持平，说明按名字查 descriptor 的线性扫（每类型方法个位数）
  在这个规模上还不构成瓶颈。它的 `ns/次` 高是因为一轮里做了 3 次调用。

## 这些数字不代表什么

* **GC 是标记-清除，没有分代**。每次回收都要扫全堆，成本与**槽位数**成正比。
  `gc.rua` 就是拿来盯这条的：一次性分配 20 万个数组时，回收成本约占 5%，其余是
  `Vec` 的真实堆分配。
* **这里没有 JIT / AOT**。这个目录的脚本走 `rua bench`（解释器）；热函数 JIT 与 AOT 见
  `bench/aot/`。`SlotType` 标注仍然没有被任何优化消费。
* **只测单线程**。没有线程 API。
* **Windows 上 `Instant` 精度约 100 ns**，`--n` 低于 10 万时噪声会盖过信号。
  这也是默认 `n = 1_000_000` 的原因。

## 换机器 / 换版本时

比绝对数字更可靠的是**同机前后对比**：改 VM 前后各跑一次，看 ns/指令的变化。
`--iters` 给 5 以上，取 best（median 受调度影响更大）。
