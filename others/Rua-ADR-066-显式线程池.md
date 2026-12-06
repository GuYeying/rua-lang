# Rua ADR-066：显式线程池（`std.thread`）

> 状态：已落地
> 日期：2026-12-06
> 关联：`thread-pool-model.md`、ADR-065（`Wire` 与任务句柄）

---

## 1. 形态

```rua
use std::thread;

let a = thread::spawn(sum, [0, 250000]);
let b = thread::spawn(sum, [250000, 500000]);
let total = thread::join(a) + thread::join(b);
```

- `spawn(f, args)`：`f` 是函数值（**无捕获**），`args` 是实参数组。返回任务句柄。
- `join(h)`：阻塞取结果。同一句柄 join 两次拿到同一个结果。
- 句柄 = `Value::Future`，堆里一格 `Handle{Pending(Done/Failed), ticket}`（ADR-065 §4）。

`spawn` 的第二个参数是**数组**而不是变参，原因很实在：宿主函数的参数个数是编译期
写死的（`Compiler::with_host(name, n)`），变参无法声明。

## 2. 三条硬约束，各有各的原因

| 约束 | 为什么 |
| --- | --- |
| 实参必须是可深拷的纯数据 | 跨线程只能过 `Wire`（ADR-065）；带 `object` / `function` 的实参在**提交时**报错 |
| 任务里不能再 `spawn` | 池容量 N，N 个任务互相等 = 死锁。`thread_local` 标记拦住 |
| 宿主必须先 `Vm::attach_unit(Arc<Unit>)` | `run(&Unit)` 只是临时借，借的那个在 `run` 返回时就没了，而 worker 可能还在跑。worker 必须持有**自己的** `Arc<Unit>` |

第三条是最容易踩的：它决定了 "能不能 spawn" 是**宿主给的**，不是脚本自带的。
没交底就报错，文案直接点名 `attach_unit` —— 而不是拿一个可能失效的指针去跑。

## 3. 实现

一条队列 + 按需起的 worker（首次提交才起，上限 `available_parallelism`，
钳到 1–32）+ 一张"票号 → 结果通道"表。

- **一次任务一个 `Vm`**：`Vm::new()` + `install()` + `attach_unit()`，任务结束整个丢掉。
  这样 worker 的堆是任务私有的，不需要"任务结束时怎么回收"这种策略。
- **worker 的 `print` 攒成文本**，`join` 时由主线程按序补打。直接在各线程打会交错成
  无法阅读的一团（设计稿 §5.3）。
- **结果只回传 `Wire` + 一句错误文案**。`RuaError` 里的 `Span` / 调用栈是那个 `Vm` 的
  坐标系，跨线程搬过来只会误导。
- **没有 shutdown**：池随 `install` 创建的 `Arc<Pool>` 一起活着，进程退出时线程自然结束。
  v1 不提供"关池"，因为脚本无处表达"之后不再用"。

## 4. 实测

本机 16 核 / Windows / release / 解释器（无 AOT）：

| 形态 | 墙钟 | 加速比 |
| --- | --- | --- |
| 串行 `sum(0, 40_000_000)` | 2564 ms | 1.00× |
| 四块各 1000 万，4 个 worker | 754 ms | **3.40×** |

85% 的并行效率。剩下的损耗是单线程解释器本身的抖动 + 结果回传的那一次 `Wire`。

## 5. 测试（`crates/rua/tests/thread.rs`，6 条）

| 测试 | 守什么 |
| --- | --- |
| `parallel_sum_matches_serial` | 并行分块合计 == 串行（语义没分叉） |
| `worker_output_is_forwarded` | worker 的输出由主线程补打，顺序是 `worker 21 / 42 / 42`（join 幂等） |
| `nested_spawn_is_rejected` | 任务里 spawn 报 `任务里不能再 spawn`（注意：在**主线程**里嵌套调用是合法的，那是普通函数调用） |
| `spawn_without_unit_is_rejected` | 没 `attach_unit` 就报错，文案点名它 |
| `fn_argument_is_rejected_at_submit` | 实参带函数 → 提交时报 `不能跨线程` |
| `live_handle_survives_gc` | 句柄留在变量里时跨 2 万次分配仍能 join —— 这是 ADR-065 里"没测到的那条"的补测 |

## 6. 明确不做

| 方向 | 原因 |
| --- | --- |
| 共享可变状态 / 锁 | 需要 GC 并发化，长期项目（设计稿 §8） |
| 通道 / 消息队列 | 有深拷 + join 就够，通道是第二套生命周期模型 |
| 抢占式调度 | 那就是 goroutine，违背"不重入"原则 |
| 嵌套 spawn / work-stealing | 死锁，v1 直接禁 |
| `freeze` 零拷贝共享 | frozen 只保证"不写"，不能让 `GcRef` 跨堆有效 |

## 7. 什么情况下推翻

- 需要"任务之间传中间结果"（生产者-消费者）→ 那时才值得加通道，而不是先加锁。
- 需要"长期驻留的 worker 堆"（任务之间共享缓存）→ 现在一次任务一个 `Vm`，
  省掉了回收策略，但也意味着跨任务不缓存任何东西。
