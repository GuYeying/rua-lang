//! 协程对象（ADR-067 B3 后半）：`async fn` 一次调用产生的、可挂起、可恢复的执行体。
//!
//! **为什么是"搬窗口"而不是状态机**：`Vm` 本来就是平表寄存器栈（`stack: Vec<Value>`）
//! 加帧表（`frames: Vec<Frame>`），一个协程就是"自己那一小段 stack + 自己那一摞 frames"。
//! 挂起 = 把窗口搬进这里，恢复 = 搬回去、从 `ip` 接着走。
//! 这是选 stackful 的全部理由：不用把函数体切成状态机，`await` 放循环里也一样。
//!
//! **GC 注意**：`stack` 里有 `GcRef`，是**有出边**的根 —— 与句柄（无出边）不同。
//! `Vm::collect()` 必须遍历所有协程的 `stack` 并从中标记，
//! 漏掉就会在挂起期间把还被引用的值回收，且只在特定 GC 时刻复现。

use crate::Frame;
use rua_core::Value;

/// 协程跑到哪一步了。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoroState {
    /// 建好了还没跑过第一条指令。
    New,
    /// 正在 `Vm` 上跑（窗口已经搬出去了）。
    Running,
    /// 在某个 `await` 处挂起，窗口在 `Coroutine` 自己手里。
    Suspended,
    /// 跑完了，结果已写进句柄。
    Done,
    /// 出错了，文案已写进句柄。
    Failed,
}

/// 一个协程的执行状态。
///
/// 三个字段合起来就是"CPU 现场"：`frames` 栈顶的帧给出下一条指令，
/// `stack` 是这些帧引用的值，`base` 是这段窗口在原栈上的起始槽号。
pub struct Coroutine {
    /// 入口函数在 `Unit.functions` 里的下标。
    pub func: usize,
    /// 恢复时从这里继续。
    pub ip: u32,
    /// 该协程的值栈窗口（挂起时脱离 `Vm.stack` 存在这里）。
    pub stack: Vec<Value>,
    /// 帧栈。栈顶是当前帧，恢复时按顺序装回 `Vm.frames`。
    // 现在驱动是跑到完，所以它暂时只写不读；真正挂起时，这里就是**搬出去的窗口**。
    #[allow(dead_code)]
    pub(crate) frames: Vec<Frame>,
    /// 窗口的起始槽号：`Frame.base / ret_slot` 都是这个坐标系里的绝对槽号，
    /// 搬动窗口时不能重算，所以要把原点一起存下来。
    pub base: u32,
    pub state: CoroState,
    /// 挂起时它在等哪个句柄（`Value::Future`）。`None` = 没在等。
    pub waiting_on: Option<Value>,
    /// 跑完之后的结果，`Poll::Done` 从这儿取。
    pub result: Option<Value>,
}

impl Coroutine {
    /// 建一个还没跑过的协程。
    pub fn new(func: usize, args: Vec<Value>) -> Self {
        Self {
            func,
            ip: 0,
            stack: args,
            frames: Vec::new(),
            base: 0,
            state: CoroState::New,
            waiting_on: None,
            result: None,
        }
    }

    /// 这个协程还能不能继续推进。
    pub fn resumable(&self) -> bool {
        matches!(self.state, CoroState::New | CoroState::Suspended)
    }
}
