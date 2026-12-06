//! 协程对象（ADR-067）：`async fn` 一次调用产生的、可挂起、可恢复的执行体。
//!
//! **这一版是"无栈"形态**：挂起时**不搬整条栈**，只搬该 `await` 点上还活着的
//! 那几格槽（`liveness::suspend_points` 算出来的 `SuspendPoint.live`），
//! 外加一个状态号。恢复时按 `frame_slots` 重新开一个窗口，把值**按原槽号**
//! 写回去，跳到那条 `Await` 重跑。
//!
//! 为什么寄存器字节码让这件事成立：操作数就是槽号（编译期常量），所以
//! "这条 `await` 之后还要用哪几格"是静态确定的；而挂起点只有 `Op::Await`、
//! 位置也是静态的。这两条加起来才是 stackless 的充分条件 —— 跟静态类型无关。
//!
//! **每层帧各存自己那一份**：`main → slow → await` 挂起时，`slow` 存它的活跃槽，
//! `main` 也在等 `slow`，同样存它自己的。恢复是自外向内逐层重建，跟 Rust 里
//! `Future` 套 `Future` 是同一个结构，只是这里每层是一个 `Coroutine` 对象。
//!
//! **GC 注意**：`payload` 里的 `Value` 是**有出边**的根（与句柄不同），
//! `Vm::collect()` 必须遍历所有协程的 `payload` 并从中标记。漏掉就会在挂起
//! 期间把还被引用的值回收，且只在特定 GC 时刻复现。

use rua_core::Value;

/// 协程跑到哪一步了。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoroState {
    /// 建好了还没跑过第一条指令。
    New,
    /// 正在 `Vm` 上跑（窗口此刻在 `Vm.stack` 里）。
    Running,
    /// 在某个 `await` 处挂起，活跃槽在 `Coroutine` 自己手里。
    Suspended,
    /// 跑完了，结果已写进句柄。
    Done,
    /// 出错了。
    Failed,
}

/// 协程手里存着什么。
///
/// 两种形态对应两个阶段，不共用字段：`Args` 是"还没起跑的实参"，
/// `Saved` 是"挂起时的活跃槽快照"。混成一个 `Vec<Value>` 会分不清
/// "这 3 个值是实参"还是"这 3 个值是第 2、5、9 格槽"。
pub enum Payload {
    /// 还没起跑：实参，按 `r0..argc` 摆。
    Args(Vec<Value>),
    /// 挂起了：`slots[i]` 这一格的值是 `vals[i]`。
    Saved { slots: Vec<u16>, vals: Vec<Value> },
}

/// 一个协程的执行状态。
///
/// 没有帧栈了：协程只有一个帧（它是被 `await` 直接驱动的那一层），
/// 恢复时重建这一个帧就够了；它的调用者是谁、挂在哪儿，由**调用者自己的**
/// `Coroutine` 记着（"我在等哪个句柄"）。
pub struct Coroutine {
    /// 入口函数在 `Unit.functions` 里的下标。
    pub func: usize,
    /// 恢复时从这里继续（就是那条 `Await` 的 `ip`：重跑它，它会把值写进目标槽）。
    pub ip: u32,
    /// 恢复状态号（`SuspendPoint.state`）。跟 `ip` 分开：`ip` 会随优化变，
    /// 状态号不该跟着变（AOT 的 resume 表要按下标索引）。
    pub resume_state: u32,
    pub payload: Payload,
    pub state: CoroState,
    /// 挂起时它在等哪个句柄（`Value::Future`）。`None` = 没在等。
    pub waiting_on: Option<Value>,
    /// 跑完之后的结果，`Poll::Done` 从这儿取。
    pub result: Option<Value>,
    /// 已经在就绪队列里排着（ADR-067 §13）。
    ///
    /// 调度器每个 tick 都会重新判断"谁可以跑了"，没有这个标志就会把同一个
    /// 协程重复入队，然后同一格窗口被跑两遍。
    pub queued: bool,
    /// 失败原因。协程挂掉时它是唯一能被**别的**协程看见的东西：
    /// 推它的那个已经拿到 `Err` 走了，而等它的协程还在 `waiting` 里。
    pub fail: Option<String>,
}

impl Coroutine {
    /// 建一个还没跑过的协程。
    pub fn new(func: usize, args: Vec<Value>) -> Self {
        Self {
            func,
            ip: 0,
            resume_state: 0,
            payload: Payload::Args(args),
            state: CoroState::New,
            waiting_on: None,
            result: None,
            queued: false,
            fail: None,
        }
    }

    /// 这个协程还能不能继续推进。
    pub fn resumable(&self) -> bool {
        matches!(self.state, CoroState::New | CoroState::Suspended)
    }
}
