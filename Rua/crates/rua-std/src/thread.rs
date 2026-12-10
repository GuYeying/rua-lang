//! 线程池的实现（ADR-066）。
//!
//! 形状很小：一条任务队列 + N 个 worker + 一张"票号 → 结果通道"表。
//!
//! | 概念 | 是什么 |
//! | --- | --- |
//! | 任务 | `Arc<Unit>` + 函数下标 + `Vec<Wire>` 实参 |
//! | worker | 自己 `Vm::new()` + 自己 `install`，一次任务一个 `Vm`（用完即弃） |
//! | 结果 | `Result<Wire, String>` + 这个任务攒下的输出文本 |
//! | 句柄 | 主 `Vm` 堆里的一格 `Handle{Pending, ticket}`；`join` 拿票号来等 |
//!
//! 三条不用商量的约束：
//!
//! 1. **worker 必须有真的 `Arc<Unit>`**。`run(&Unit)` 只是临时借，借的那个在
//!    `run` 返回时就没了，而 worker 可能还在跑。所以 `Vm::attach_unit` 是 `spawn`
//!    的前置条件，没交底就明确报错。
//! 2. **禁止嵌套 spawn**。池容量 N，N 个任务各自等待子任务就是死锁；
//!    `thread_local` 标记拦住它。
//! 3. **worker 的 `print` 不直接打到标准输出**。攒成文本，`join` 时由主线程
//!    按序补打 —— 交错输出没法读（设计稿 §5.3）。

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};

use rua_bytecode::Unit;
use rua_core::wire::Wire;
use rua_core::{ErrorKind, GcRef, RuaError, Span, Value};
use rua_vm::{Completions, JobState, Vm};

thread_local! {
    /// 当前线程是不是池里的 worker。`spawn` 用它拦嵌套。
    static IN_WORKER: Cell<bool> = const { Cell::new(false) };
}

/// 池里跑的一单。
struct Job {
    task: Task,
    reply: Sender<(Result<Wire, String>, String)>,
    /// 票号：worker 用它去 `crefs` 里找回"这单对应哪个句柄、往哪儿投递"。
    ticket: u64,
}

/// 池能跑两种活。
///
/// 第二种是给 `std.io` 的异步版用的（ADR-068）：**读一个文件不需要 `Vm`**，
/// 硬把它包成脚本函数反而要造一个空函数、再想办法把路径传进去。这里直接收
/// 一个闭包，worker 在池线程上把它跑掉、结果按 `Wire` 送回主线程 —— 和
/// `thread::spawn` 走同一条投递路（`crefs` + `Completions`），所以 `await`
/// 那边一行都不用改。
// `Blocking` 只有 `io` 那条线用；只开 `thread` 时它就是死代码，
// 但留着比按 feature 拆枚举干净 —— 池的投递路径只有一条。
#[cfg_attr(not(feature = "io"), allow(dead_code))]
enum Task {
    /// 脚本函数：worker 自己开一个 `Vm` 跑。
    Rua {
        unit: Arc<Unit>,
        func: usize,
        args: Vec<Wire>,
    },
    /// 一段阻塞的宿主代码（文件 IO 这类）。
    Blocking(Box<dyn FnOnce() -> Result<Wire, String> + Send>),
}

pub(crate) struct Pool {
    queue: Mutex<Vec<Job>>,
    ready: Condvar,
    /// 已起的 worker 数，不超过 `cap`。
    started: AtomicUsize,
    cap: usize,
    /// 票号 → 结果通道。`join` 从这里把通道取走（取走之后第二次 join 读句柄里的状态）。
    slots: Mutex<HashMap<u64, Receiver<(Result<Wire, String>, String)>>>,
    /// 票号 → (句柄, 投递口)。worker 跑完就把结果塞进投递口，主线程在
    /// `await` 的轮询点收 —— 这就是 `await` 不用等 `join` 的那条路。
    crefs: Mutex<HashMap<u64, (GcRef, Completions)>>,
    next: AtomicU64,
}

impl Pool {
    pub(crate) fn new() -> Arc<Pool> {
        let cap = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .clamp(1, 32);
        Arc::new(Pool {
            queue: Mutex::new(Vec::new()),
            ready: Condvar::new(),
            started: AtomicUsize::new(0),
            cap,
            slots: Mutex::new(HashMap::new()),
            crefs: Mutex::new(HashMap::new()),
            next: AtomicU64::new(1),
        })
    }

    /// 提交任务，返回票号。线程按需起（第一次提交才起，之后复用）。
    fn submit(self: &Arc<Self>, task: Task) -> u64 {
        let (tx, rx) = channel();
        let ticket = self.next.fetch_add(1, Ordering::Relaxed);
        self.slots.lock().unwrap().insert(ticket, rx);
        self.queue.lock().unwrap().push(Job {
            ticket,
            task,
            reply: tx,
        });
        // 起线程放在入队之后：worker 一起来就能取到活，不用空转一轮。
        if self.started.load(Ordering::Relaxed) < self.cap {
            self.started.fetch_add(1, Ordering::Relaxed);
            let pool = Arc::clone(self);
            let _ = std::thread::Builder::new()
                .name("rua-worker".into())
                .spawn(move || worker_loop(pool));
        }
        self.ready.notify_one();
        ticket
    }

    /// 取走某张票的结果通道。取走之后同一张票就没有第二份了。
    fn take(&self, ticket: u64) -> Option<Receiver<(Result<Wire, String>, String)>> {
        self.slots.lock().unwrap().remove(&ticket)
    }

    /// 句柄建好之后把"票号 → (句柄, 投递口)"挂上。建句柄必须晚于 `submit`
    /// （票号由它分配），所以这条路只能事后补。
    fn bind(&self, ticket: u64, cref: GcRef, comp: Completions) {
        self.crefs.lock().unwrap().insert(ticket, (cref, comp));
    }
}

fn worker_loop(pool: Arc<Pool>) {
    IN_WORKER.with(|c| c.set(true));
    loop {
        let job = {
            let mut q = pool.queue.lock().unwrap();
            while q.is_empty() {
                q = pool.ready.wait(q).unwrap();
            }
            q.pop().unwrap()
        };
        let Job { task, reply, ticket } = job;
        let out = run_job(task);
        // 投递：主线程 `await` 这个句柄时能直接看见"好了"，不必先 `join`。
        // worker 手里只有 `GcRef`（一个下标）和 `Wire`（`Send`），不碰主线程的堆。
        let bound = pool.crefs.lock().unwrap().remove(&ticket);
        if let Some((cref, comp)) = bound {
            let mut q = match comp.lock() {
                Ok(q) => q,
                Err(p) => p.into_inner(),
            };
            q.push((cref, out.0.clone()));
        }
        let _ = reply.send(out);
    }
}

/// 跑一个任务：新 `Vm`、装宿主、还原实参、跑、导出结果。
///
/// 一次任务一个 `Vm`：worker 的堆是**任务私有**的，任务结束整个丢掉，
/// 不担心上一单的对象漏到下一单（也就不需要"任务结束时回收"这种策略）。
fn run_job(task: Task) -> (Result<Wire, String>, String) {
    match task {
        // 阻塞活没有输出可攒：它的产出就是那个返回值。
        Task::Blocking(f) => (f(), String::new()),
        Task::Rua { unit, func, args } => run_rua_job(&unit, func, &args),
    }
}

fn run_rua_job(unit: &Arc<Unit>, func: usize, args: &[Wire]) -> (Result<Wire, String>, String) {
    let mut vm = Vm::new();
    crate::install(&mut vm);
    vm.attach_unit(Arc::clone(unit));

    let buf = Arc::new(Mutex::new(String::new()));
    let sink = Arc::clone(&buf);
    vm.set_output(move |s| {
        let mut b = sink.lock().unwrap();
        b.push_str(s);
        b.push('\n');
    });

    let mut vals = Vec::with_capacity(args.len());
    for w in args {
        match vm.from_wire(w) {
            Ok(v) => vals.push(v),
            Err(e) => return (Err(e.message), String::new()),
        }
    }
    let r = match vm.run(unit, func, vals) {
        Ok(v) => vm.to_wire(&v).map_err(|e| e.message),
        Err(e) => Err(e.to_string()),
    };
    let text = buf.lock().unwrap().clone();
    (r, text)
}

pub(crate) fn install(vm: &mut Vm, pool: Arc<Pool>) {
    let p = Arc::clone(&pool);
    vm.register("__std_thread_spawn", move |vm: &mut Vm, args: &[Value]| {
        spawn_impl(vm, &p, args)
    });

    let p = Arc::clone(&pool);
    vm.register("__std_thread_join", move |vm: &mut Vm, args: &[Value]| {
        join_impl(vm, &p, args)
    });
}

fn spawn_impl(vm: &mut Vm, pool: &Arc<Pool>, args: &[Value]) -> Result<Value, RuaError> {
    if IN_WORKER.with(|c| c.get()) {
        return Err(err(
            "a task cannot spawn: the pool has a fixed size, so tasks waiting on each other would deadlock",
        ));
    }
    let func = match args.first() {
        Some(Value::Func(f)) => f.0 as usize,
        Some(other) => return Err(mismatch("spawn", "function", other)),
        None => return Err(err("`spawn` needs two arguments: the function and an array of arguments")),
    };
    // worker 要持有真的 `Arc<Unit>`：借来的 `&Unit` 在 `run` 返回时就没了。
    let unit = vm.unit_arc().ok_or_else(|| {
        err("`spawn` needs the artifact from the host: call `Vm::attach_unit(Arc<Unit>)` before `run`")
    })?;
    let arg_array = args
        .get(1)
        .ok_or_else(|| err("`spawn` needs two arguments: the function and an array of arguments"))?;

    // 实参在这里就过一遍 Wire：带 object / function 的实参**提交时**报错，
    // 而不是等 worker 崩在一半。
    let wire = vm.to_wire(arg_array)?;
    let list = match wire {
        Wire::Array(items) => items,
        _ => return Err(mismatch("spawn", "array", arg_array)),
    };

    let ticket = pool.submit(Task::Rua { unit, func, args: list });
    let h = vm.new_job_with_ticket(Some(ticket), JobState::Pending);
    // 让 worker 知道往哪个句柄投递。
    if let Value::Future(r) = h {
        pool.bind(ticket, r, vm.completions());
    }
    Ok(h)
}

fn join_impl(vm: &mut Vm, pool: &Arc<Pool>, args: &[Value]) -> Result<Value, RuaError> {
    let h = args.first().ok_or_else(|| err("`join` needs a task handle"))?;

    // 已经结束的（含失败）直接给；join 幂等。
    if !matches!(vm.job_state(h)?, JobState::Pending) {
        return finish(vm, h);
    }

    let ticket = vm
        .job_ticket(h)?
        .ok_or_else(|| err("this handle is not a thread-pool task (an async future? that comes later)"))?;
    let rx = pool
        .take(ticket)
        .ok_or_else(|| err("this task result was already taken"))?;

    let (res, out) = rx
        .recv()
        .map_err(|_| err("the worker thread died: the result never came back"))?;
    // 输出按 worker 攒下的顺序补打，主线程这边看见的是一整段，不是交错的行。
    if !out.is_empty() {
        for line in out.lines() {
            vm.emit_output(line);
        }
    }
    match res {
        Ok(w) => vm.set_job_state(h, JobState::Done(w))?,
        Err(msg) => vm.set_job_state(h, JobState::Failed(msg))?,
    }
    finish(vm, h)
}

fn finish(vm: &mut Vm, h: &Value) -> Result<Value, RuaError> {
    let w = vm.job_take(h)?;
    vm.from_wire(&w)
}

fn err(msg: &str) -> RuaError {
    RuaError::new(ErrorKind::HostError, msg, Span::default())
}

fn mismatch(name: &str, want: &str, v: &Value) -> RuaError {
    RuaError::new(
        ErrorKind::TypeMismatch,
        format!("`{name}` takes {want}, found {:?}", v.kind()),
        Span::default(),
    )
}

/// 把一个**阻塞的宿主动作**丢到池里跑，返回可以直接 `await` 的句柄
/// （ADR-068：文件 IO 的异步版走这条）。
///
/// 与 `spawn` 的区别只有一点：这里不收脚本函数，收闭包。读一个文件不需要
/// `Vm`，硬包成脚本函数就得造一个空函数再把路径塞进实参数组。
///
/// 闭包里**不能碰 `Value`**：它会在池线程上跑，那里的堆不是这边的堆。
/// 所以签名要求它自己产一个 `Wire`（与堆无关）。
#[cfg_attr(not(feature = "io"), allow(dead_code))]
pub(crate) fn spawn_blocking(
    vm: &mut Vm,
    pool: &Arc<Pool>,
    f: impl FnOnce() -> Result<Wire, String> + Send + 'static,
) -> Value {
    let ticket = pool.submit(Task::Blocking(Box::new(f)));
    let h = vm.new_job_with_ticket(Some(ticket), JobState::Pending);
    if let Value::Future(r) = h {
        pool.bind(ticket, r, vm.completions());
    }
    h
}