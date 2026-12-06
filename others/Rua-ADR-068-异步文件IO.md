# Rua ADR-068：`std.io` 的异步版 —— 阻塞活丢给池

> 状态：已实现（`crates/rua-std/src/thread.rs` / `crates/rua-std/src/lib.rs` / `std/io.rua`）
> 日期：2026-12-06
> 关联：ADR-065（`Wire`）、ADR-066（显式线程池）、ADR-067（异步与协程）

---

## 1. 问题

`std.io` 的五个函数都是**同步阻塞**的：`read_text` 一调，`Vm::run` 这一整条
调用栈就停在 `read()` 上。在没有协程的年代这没问题 —— 反正也没别的事可做。

有了协程之后这就是个洞：`await time::sleep(10)` 能睡着让出，`io::read_text`
却把**整个调度器**按住。一个脚本读十个文件，协程写得再漂亮，实际是串行的；
更糟的是 `await sleep` 的定时器在这段时间里也停摆。

## 2. 决定

给五个函数各配一个 `_async` 版：**同一条磁盘操作，丢到线程池上跑**，主线程拿
一个句柄回去，`await` 它就等结果。

```rua
async fn main() {
    await io::write_text_async("a.txt", "hello");
    let s = (await io::read_text_async("a.txt")) as string;
    // 读的这段时间，别的协程照跑
}
```

语义与同步版**逐条对齐**，不做"异步版换一套错误处理"这种事：

| 函数 | 失败时 |
| --- | --- |
| `read_text_async` | `None`（与同步版同：读不到是最常见的正常情况） |
| `write_text_async` / `append_text_async` | `await` 抛错，带操作名、路径、OS 原因 |
| `exists_async` | 从不抛错 |
| `list_dir_async` | 空数组 |

## 3. 怎么接上的：池多了一种活

池原来只会跑**脚本函数**（`Task::Rua`：给 `unit` + 函数号 + 实参 `Wire`，worker
自己造一个 `Vm` 跑）。文件 IO 不需要 `Vm`，硬把它包成脚本函数等于为了塞一个路径
字符串去造一个空函数。

所以 `Task` 分成两种：

```rust
enum Task {
    Rua { unit: Arc<Unit>, func: usize, args: Vec<Wire> },
    Blocking(Box<dyn FnOnce() -> Result<Wire, String> + Send>),
}
```

`run_job` 按类型分派；`Task::Blocking` 的产出就是那个闭包的返回值，没有"打印输出"
可攒（脚本任务才有）。投递路径**一行没改**：worker 跑完把 `Wire` 塞进
`Completions`，主线程 `probe_await` 去取。于是 `spawn_blocking` 是个十行的函数：

```rust
pub(crate) fn spawn_blocking(vm: &mut Vm, pool: &Arc<Pool>, f: ...) -> Value {
    let ticket = pool.submit(Task::Blocking(Box::new(f)));
    let h = vm.new_job_with_ticket(Some(ticket), JobState::Pending);
    if let Value::Future(r) = h { pool.bind(ticket, r, vm.completions()); }
    h
}
```

**闭包里不能碰 `Value`**，这是这条路的硬约束：闭包在池线程上跑，那里的堆不是这边的堆
（ADR-065）。所以签名要求它自己产一个 `Wire` —— 与堆无关的那种值。`std.io` 的闭包
只捕获 `String`（路径、内容），产 `Wire::Str` / `Wire::Bool` / `Wire::None` / `Wire::Array`，
天然满足。

## 4. 为什么不是 epoll / IOCP

这是本条 ADR 最该写清楚的地方，因为"异步 IO"这四个字通常指的就是它。

**普通文件的 fd 永远是"就绪"的。** 读磁盘不会让 fd 变成不可读，它只会让线程在
缺页上阻塞。把普通文件塞进 `epoll`，每次都是"立刻可读"，读的时候该阻塞还是阻塞 ——
`epoll` 帮不上忙。真正的非阻塞文件 IO 只有两条路：

- Linux：`io_uring`（或 `O_DIRECT` + `AIO`，坑多）；
- Windows：重叠 IO + `IOCP`（`ReadFileEx` / `OVERLAPPED`）。

两条都是"另一档工程"：要自己管缓冲区生命周期、完成事件、取消语义，还得为两个平台
各写一套。收益只在**海量并发小文件**时显出来 —— 那不是脚本语言的主场景。

而线程池这条路：普通文件读写的瓶颈是盘和内核，不是线程切换。十个协程读十个文件，
池里十个线程并行读，墙钟时间就是最慢那个；要的是"不挡别的协程"，已经拿到。

于是本 ADR 划一条边界：**`std.io` 的异步版是"不挡调度器"，不是"零线程"。**
将来真要做 socket / 高并发网络，那是另一个模块（`std.net` 之类），那时才上
`epoll` / `IOCP`，而且它要的是"就绪通知"，与这里的"阻塞活外包"是两套机制，
不冲突。

## 5. 池是共用的

`std.thread` 和 `std.io` 用**同一个池**：`rua-std` 的 `install` 里建一次，两个
installer 各拿一个 `Arc`。

理由是别把线程数乘二：一个脚本既 `thread::spawn` 又 `await io::read_text_async` 时，
两拨线程除了抢同一块 CPU 没有别的作用。代价是两类活互相排队 —— 理论上一个超长的
`thread::spawn` 会推迟一次文件读。接受：池大小是按核数定的，本来就是给"少量粗活"用的。

顺带把 `thread` 模块的门从 `feature = "thread"` 放宽到 `any(thread, io)`：池本身不依赖
脚本层的线程能力，io 单独开着也该能用它的投递。

## 6. 不做

- **不加 `io_uring` / `IOCP`**：见 §4。
- **不做 `std.net`**：网络是宿主的授权决定（ADR-037 的口径），不进标准库。
- **异步版不新增 `read_bytes` / `write_bytes`**：现在只有文本接口。字节接口当初要等
  `Kind::Bytes`，而那个类型已随运行期 C ABI 一起删除（ADR-077）—— 要加字节 IO，
  得自己定义"一块字节"的表示，不能沿用 `bytes`。
- **不做取消**：`await` 一个已经提交给池的读，中途没有"算了"的语义 —— 池线程
  已经在 `read()` 里了，取消只能等它回来再丢弃结果。要取消得先有可中断的 IO。

## 7. 守住了什么（测试）

`crates/rua/tests/io_async.rs`（`io` feature 关时整文件不编译）：

1. `async_io_matches_the_blocking_versions` —— 写、追加、读、`None`、`exists`、
   `list_dir` 六条语义逐条对齐同步版；
2. `concurrent_reads_all_get_the_whole_file` —— 四个协程同时读同一个 3 MB 文件，
   各自都拿到完整长度（投递没串线）；
3. `awaiting_io_does_not_stop_other_coroutines` —— 读 4 MB 期间，另一个协程的
   ticker 至少推进一次（不挡调度器）。次数只断言 `>= 1`：盘快慢不同，写死数字必 flaky。