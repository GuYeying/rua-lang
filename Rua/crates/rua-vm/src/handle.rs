//! 任务句柄：`Kind::Future` 的落点（ADR-065 §4、线程池第 2 步）。
//!
//! 线程池和异步都用这一个表示：一个 `Value::Future(GcRef)` 指向堆里的一格
//! [`Handle`]，格里放"还没好 / 好了是什么 / 怎么坏的"。
//!
//! 两条防错，都不是可选的：
//!
//! 1. **owner token**。`GcRef` 是 `(index, generation)`，两个新建的 `Vm` 第一格
//!    都是 `(0, 0)` —— 光靠它分不出"这是别人家的句柄"。所以每个 `Vm` 出生时拿一个
//!    进程内唯一的编号，句柄记下它，取用时对一下。
//! 2. **失效即报错**。GC 把没人引用的句柄收走之后，旧 `GcRef` 的代际就对不上，
//!    这时必须报"句柄已失效"，不能读到后来复用这一格的别的东西。

use std::sync::atomic::{AtomicU64, Ordering};

use rua_core::wire::Wire;
use rua_core::{ErrorKind, RuaError, Span, Value};

use crate::Vm;

/// 进程内唯一的 `Vm` 编号。`Relaxed` 够用：它只用来判等，不参与同步。
static NEXT_OWNER: AtomicU64 = AtomicU64::new(1);

/// 取一个新编号。`Vm::new` 调它。
pub(crate) fn next_owner() -> u64 {
    NEXT_OWNER.fetch_add(1, Ordering::Relaxed)
}

/// 一个任务 / 异步 future 的状态。
#[derive(Clone, Debug, PartialEq)]
pub enum JobState {
    /// 已提交，还没结果。线程池里这是常态；异步里对应"还没被 poll 完"。
    Pending,
    /// 好了。结果已经过 [`Wire`]，与产生它的那个 `Vm` 的堆无关。
    Done(Wire),
    /// 坏了。存文案而不是 `RuaError`：错误里有 `Span` 与调用栈，那是**那个**
    /// `Vm` 的坐标系，跨线程搬过来只会误导，所以只留一句人话。
    Failed(String),
}

pub(crate) struct Handle {
    /// 创建它的 `Vm`。
    pub owner: u64,
    /// 池里的票号。`join` 拿它去池里等结果；异步的 future 没有票（`None`）。
    pub ticket: Option<u64>,
    /// 这个句柄背后如果是**协程**（`async fn` 的调用结果），这里是它在
    /// `Vm.coros` 里的下标（ADR-067）。`None` = 线程池任务或已完成的 Future。
    ///
    /// 为什么复用同一个句柄而不新立 `Value::Coro`：`await` 的静态类型就是
    /// `Future<T>`，运行期就该是同一个值种类；另立一种会让"两型共用"名不副实。
    pub coro: Option<usize>,
    pub state: JobState,
}

impl Vm {
    /// 造一个句柄。返回的 `Value::Future` 就是脚本手里的那个东西。
    pub fn new_job(&mut self, state: JobState) -> Value {
        self.new_job_with_ticket(None, state)
    }


    /// 造一个**协程**句柄（ADR-067）：值仍是 `Future`，但背后不是池任务，
    /// 而是 `Vm.coros[coro]` 那个可挂起、可恢复的执行体。
    ///
    /// 初态 `Pending` —— 协程还没跑过；它被 `await` 推进到完成时才会变 `Done`。
    pub fn new_coro(&mut self, coro: usize) -> Value {
        let h = Handle {
            owner: self.owner,
            ticket: None,
            coro: Some(coro),
            state: JobState::Pending,
        };
        Value::Future(self.handles.insert(h))
    }

    /// 造一个带票号的句柄（线程池用：票号 → 池里的结果通道）。
    pub fn new_job_with_ticket(&mut self, ticket: Option<u64>, state: JobState) -> Value {
        let h = Handle {
            owner: self.owner,
            ticket,
            coro: None,
            state,
        };
        Value::Future(self.handles.insert(h))
    }

    /// 句柄的票号。不是句柄 / 不属于本 `Vm` 都会报错。
    pub fn job_ticket(&self, v: &Value) -> Result<Option<u64>, RuaError> {
        let r = match v {
            Value::Future(r) => *r,
            other => {
                return Err(RuaError::new(
                    ErrorKind::TypeMismatch,
                    format!("this is not a task handle (it is {})", other.kind() as u8),
                    Span::default(),
                ));
            }
        };
        let h = self.handles.get(r).ok_or_else(unusable_handle)?;
        if h.owner != self.owner {
            return Err(unusable_handle());
        }
        Ok(h.ticket)
    }

    /// 读状态（不消费）。
    ///
    /// 刻意**不做消费语义**：`join` 两次拿到同一个结果，比引入一个"句柄已取走"
    /// 的新错误状态更省事，也不解决任何真问题。
    pub fn job_state(&self, v: &Value) -> Result<&JobState, RuaError> {
        let r = match v {
            Value::Future(r) => *r,
            other => {
                return Err(RuaError::new(
                    ErrorKind::TypeMismatch,
                    format!("this is not a task handle (it is {})", other.kind() as u8),
                    Span::default(),
                ));
            }
        };
        let h = self.handles.get(r).ok_or_else(unusable_handle)?;
        if h.owner != self.owner {
            return Err(unusable_handle());
        }
        Ok(&h.state)
    }

    /// 改状态。池的 worker 用它在任务结束时把结果落进去。
    pub fn set_job_state(&mut self, v: &Value, state: JobState) -> Result<(), RuaError> {
        let r = match v {
            Value::Future(r) => *r,
            other => {
                return Err(RuaError::new(
                    ErrorKind::TypeMismatch,
                    format!("this is not a task handle (it is {})", other.kind() as u8),
                    Span::default(),
                ));
            }
        };
        let h = self.handles.get_mut(r).ok_or_else(unusable_handle)?;
        if h.owner != self.owner {
            return Err(unusable_handle());
        }
        h.state = state;
        Ok(())
    }

    /// 取结果：`Done` 给值，`Pending` 报"还没结束"，`Failed` 把文案抛回去。
    ///
    /// 阻塞等待**不在这里** —— 等是池的事（条件变量），这里只管读一格。
    pub fn job_take(&self, v: &Value) -> Result<Wire, RuaError> {
        match self.job_state(v)? {
            JobState::Done(w) => Ok(w.clone()),
            JobState::Pending => Err(RuaError::new(
                ErrorKind::UserError,
                "the task has not finished: join it before reading the result",
                Span::default(),
            )),
            JobState::Failed(msg) => Err(RuaError::new(
                ErrorKind::UserError,
                format!("task failed: {msg}"),
                Span::default(),
            )),
        }
    }

    /// 堆里现有几个句柄（测试用：断言 GC 真的收得掉）。
    pub fn handle_count(&self) -> usize {
        self.handles.len()
    }
}

/// "用不了"这一个错误，不分"别人家的"和"已经回收的"。
///
/// 原因：两种情况的**表现完全一样** —— 这个 `GcRef` 在当前 `Vm` 的句柄表里
/// 要么没有那一格，要么代际对不上，要么格子里是别人的。硬要分开就得先信
/// `GcRef`，而它恰恰是唯一不可信的东西。合成一句反而更准确：这个句柄在
/// 这儿不能用。
fn unusable_handle() -> RuaError {
    RuaError::new(
        ErrorKind::StaleObject,
        "this task handle does not belong to the current VM: it was created in another VM or already collected",
        Span::default(),
    )
}
