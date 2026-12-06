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
2. **含 `await` 的函数不进 AOT/JIT**。机器码的帧布局由 codegen 决定，中途挂起要它
   也懂协程 —— 所以 v1 沿用现有做法：命中就退回解释器。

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
