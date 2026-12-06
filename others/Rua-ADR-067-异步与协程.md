# Rua ADR-067：异步 —— `async fn` / `await expr` 的语义与分期

> 状态：设计定稿，实现中（语法层起）
> 日期：2026-12-06
> 关联：ADR-065（`Wire` / 句柄）、ADR-066（线程池）、`async-future-model.md`

---

## 1. 目标是什么，不是什么

**是**：Python `asyncio` 级别的协程 —— `async fn` 调用得到协程对象，`await` 在函数体
**中间**挂起，单线程上跑成千上万个，协作式让出。

**不是**：goroutine。抢占式、任意指令边界让出、M:N 调度到多线程，那需要并发 GC 与栈增长，
是另一条路。

## 2. 语法：`await` 是前缀关键字

```rua
async fn fetch(url: string) -> string { ... }

async fn main() {
    let a = await fetch("a");
    let total = await fetch("c") + 1;     // (await fetch("c")) + 1
}
```

- `await` 绑定**紧跟的 primary**（调用 / 下标 / 字段链），不吞后面的二元运算 ——
  与 Python 的 `await_primary: 'await' primary` 同一条规则。
- `await` 是保留字，所以不存在 `.await` 字段名，解析器不必在 `.` 后面做特判。
  这是选前缀而不是后缀（Rust 风格）的实际理由。
- **`await` 只能出现在 `async fn` 里**，写在外面是编译期错误。

## 3. 实现走 stackful，不走 Python 的 stackless

| | Python | 我们 |
| --- | --- | --- |
| `async fn` 编译成 | 状态机，每个 `await` 一个状态 | 普通函数体 + 挂起点 |
| 挂起时保存 | 局部变量搬进状态结构 | 协程自带的值栈 + 帧栈整段存起来 |
| `await` 位置 | 受编译器切段能力限制 | 任意位置（循环里、嵌套调用里） |

我们的解释器本来就是"平表寄存器栈 + 帧表"，一个协程天然就是
`Coroutine { stack: Vec<Value>, frames: Vec<Frame>, ip, func }` —— 挂起 = 把当前窗口
存进协程对象，恢复 = 塞回去、从保存的 ip 继续。不需要把函数切段。

代价两条，都是硬的：

1. **GC 要把挂起协程的栈当根扫**。它们不在 `Vm.stack` 上，而是堆里某个对象的
   `Vec<Value>`，标记阶段必须走进去（与句柄不同：这里有出边）。
2. **含 `await` 的函数不进 AOT/JIT**（这是**临时**取舍，见 §9）。机器码的帧布局由 codegen
   决定，中途挂起要它也懂协程 —— 所以 v1 沿用现有做法：命中就退回解释器。
   注意 `can_compile` 是**按函数**判的：async 函数体退回解释器，它调用的热函数照旧是机器码，
   损失被限制在函数体自己身上，不是整程序塌方。

## 4. 分期与验收

| 阶段 | 内容 | 验收 |
| --- | --- | --- |
| A ✅ | 值级 Future：句柄（`Kind::Future`）+ `Wire` 回传 + `join` | 线程池三步 |
| B1 | 语法：`async fn`、`await expr`、AST 节点、`Op::Await` | 解析/反汇编正确，静态检查拦住"await 非 Future"与"await 不在 async fn 里" |
| B2 | 类型：`Ty::Future(Box<Ty>)`；async fn 的**调用类型**是 `Future<T>`，函数体里 `return` 仍按 `T` 查 | `let v: string = await fetch(x)` 通；`let v: string = fetch(x)` 报错 |
| B3 | 挂起：协程帧存取 + `Op::Await` 未就绪分支 | 一个线程里两个协程交替跑，各自 `await` 不阻塞对方 |
| B4 | GC：挂起协程栈作为根 | 挂起状态跨多次 `collect()` 后仍能恢复，值不被误收 |
| C | executor：就绪队列 + 定时器（`sleep`）+ 池完成事件 | 10 个协程各 `await sleep(100)`，总耗时 ≈ 100ms 而不是 1000ms |
| D | IO 就绪（IOCP / epoll / kqueue）或"文件 IO 丢池里"的折中 | 按平台 |
| E | 组合子：`join_all` / `race` / 超时取消 | — |

**B1 的临时语义（必须写清，防止被依赖）**：`async fn` 的函数体在**调用时**就跑完，
返回一个**已完成的** Future。也就是说 B1 阶段 `await` 永远不挂起。
真正的惰性求值在 B3 落地，那时"调用不执行体、`await` 才推进"才是最终语义。
在这之前不要写依赖调用时序的代码。

## 5. `Future` 是 struct，不是 trait

`Kind::Future` 是一个一等值，堆里一格 `Handle`，状态机 `Pending / Done(Wire) / Failed`。
脚本侧不能自己实现 Future —— 那等于让脚本定义调度语义，`Vm` 目前扛不住。
真要开放，是 E 之后的事，形态应是"传一个 poll 回调"而不是 trait。

## 6. 完成源与协程是两件事

协程回答"等待时谁在跑"，完成源回答"什么事件把它叫醒"：

| 完成源 | 现在 | 落地阶段 |
| --- | --- | --- |
| 线程池任务 | ✅ | A |
| 定时器 | ❌ | C |
| IO 就绪 | ❌ | D |

单核机器上 `await` 一个 CPU 任务不会让总时长变短，但**别的协程不会被卡住** —— 那也是收益。
不要承诺"异步一定更快"。

## 7. 错误传播

`?` 与 `Result` 要能穿过 `await`：协程挂起时，`Result` 的错误不是"立刻抛"，而是
"恢复后在该点抛出"。所以 B3 必须同时决定：挂起期间栈上那个 `Result` 值归谁持有
（答案：归协程的栈，GC 当根扫）。

## 8. 什么情况下推翻

- 如果"任意位置 `await`"的实现代价远超预期（帧存取 + 类型检查的交互），退到 Python 的
  stackless：`await` 只允许出现在语句顶层，由编译器切段。这是降级方案，不是首选。
- 如果需要抢占（真 goroutine），整个 GC 与 `Vm` 模型要重做，不在本项目范围内。

---

## 9. AOT 能不能编异步：能，但只能靠状态机降低

§3 第二条把"含 `await` 不进 AOT"写成了限制。它不是边界，是**待实现的优化项**，
理由如下 —— 写成结论是因为它反过来约束了 B 阶段的实现选择。

**"把机器栈存起来"这条路不可取。** 生成码的值活在寄存器与溢出槽里，要在 `await` 处挂起
只能整段搬走原生栈：Windows 要吃 Fiber，Linux 要吃 `swapcontext`（Boost.Context 那一套）。
搬走之后 GC 怎么扫？指针散在原生栈的溢出槽里，没有帧描述就只能保守扫描 ——
我们辛苦做的精确位图 GC 全部作废。**能跑，但把 GC 拖回保守时代**，不值得。

**状态机是唯一在精确 GC 下成立的形态，而且我们比 Python 好做得多。** 字节码是寄存器式、
槽位在编译期就固定，于是：

- `await` 点是**静态的**（每个 `Op::Await` 一条指令一个状态号），不需要动态判定挂在哪；
- 挂起帧 = 该函数槽位窗口里**仍然活跃**的那几个槽，写成 `[Value; k]`；
  活跃集合用一次前向数据流得到。它与解释器里 `Frame{func, base, ret_ip, ret_slot}`
  划出的那段窗口是同一片内存，所以描述符就是 `(n_slots, [(state, ip, live_slots)])`；
- 恢复 = 把 `[Value; k]` 塞回槽位、按 resume 表跳回那条指令。`loop` 里的 `await`
  只是回边复用状态，不增加复杂度。

**快路径几乎不花钱**：`Op::Await` 编出来就是"判一次、已就绪就取槽不挂起"，只有未就绪才写帧、
存状态号、返回 Suspend。线程池回来的句柄绝大多数时候已经 `Done`，所以 AOT 跑异步函数的
额外开销基本等于零。

**代价与排序**：一套寄存器字节码上的活跃变量分析 + 每函数 resume 表 + 从 Suspend 重新进入的
入口 + GC 把挂起帧当根扫。这是独立一阶段的工作，且**必须排在 C（executor）之后** ——
没有就绪队列，机器码里"返回 Suspend"之后没人叫它继续。

**顺带一个未决口子**：若这套降低做在**字节码层**而不是 codegen 里，解释器也能用同一份产物，
那就等于把 §3 的 stackful 换成 stackless，两套实现并一套。现在不换（stackful 在解释器里
几乎零成本：存窗口就是 memcpy 一段切片），等 AOT-async 真要动手时，有真实代码可量再决定。
## 10. B3 现状：驱动能跑通，挂起还没有

`async fn` 的调用现在**只建协程**（`Op::CallAsync` 把函数下标和实参塞进
`Vm.coros`，返回一个 `Value::Future` 句柄），函数体一行都不执行。跑到
`await` 时才驱动 —— 由 `Vm::await_value` 分派：

- 协程句柄、状态是 `New` / `Suspended` → 驱动它；
- 协程句柄、状态是 `Done` → 直接取（`await` 幂等）；
- 线程池任务 `Pending` → 报错，**不阻塞**（单线程 executor 自己等自己 = 死锁，
  要等去 `thread::join`）；
- `MakeFuture` 造出的已完成 Future → 只差一次拆包。

驱动本身是**跑到完**，不是跑到挂起：`CoroState::Suspended` 这个状态目前没有
任何一条代码路径会写进去。所以现在拿到的是"惰性 + 递归嵌套"，还没有并发收益 ——
两个协程轮转要等 C 阶段就绪队列。

**踩过的三个坑（都已修，别走回头路）：**

1. **`Vm::run` 不能重入。** 它假定自己从空栈空帧起手（`stack.clear()`、
   `frames.clear()`），在解释器循环里调它就等于把调用者的帧抹掉，下一轮
   `frames.last()` 直接撞"至少一帧"。驱动必须用 `run_nested` ——
   它不清栈不清帧，把被调函数跑在**当前执行流之上**，外层局部变量仍是 GC 的根。
2. **`CallAsync` 的 `argc` 是 `b` 本身，不是 `r!(b)`。** 实参个数不是槽号，
   加 `frame_base` 会读到窗口外面（`index out of bounds`），而且只在嵌套调用时
   才炸（顶层 `frame_base == 0`，看起来一切正常）。
3. **协程体的 `Return` 已经过 `MakeFuture`。** 所以驱动拿到的返回值通常是一个
   **已完成的 Future**，要掏它的结果，不能再 `to_wire` 包一层 —— 否则
   `await f()` 得到 `Future<Future<T>>`，运行期报"这个值不能跨线程"。

**留给下一步的（都是硬缺口，不是收尾）：**

- `CoroState::Suspended` 没有生产者：真正的"跑一行/跑到挂起"驱动入口还不存在，
  需要给 `execute` 一个"跨过某帧就停"的边界（`Coroutine.frames` 目前只写不读）；
- `Vm.coros[*].stack` 还没进 `collect()` 根集：协程挂起时它的值会被误收；
- `job_take` / `job_state` / `join` 碰到协程句柄还在报"先 join"，文案误导，
  要按 `coro` 分派；
- 跨模块 / 动态调用拿不到本模块签名，退回同步 `Call`（语义不错，但不惰性）。
