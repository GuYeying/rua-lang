//! 寄存器式解释器。
//!
//! 两条刻意约束（设计文档 §0、§8.3）：
//! 1. 帧在虚拟值栈上紧邻排列，且**可整体 memcpy** —— 给 v2 的 async / generator 留门。
//! 2. 新帧 `argc..frame_slots` 必须清零为 `None`，否则 GC 会扫到上一帧残留的 `GcRef`。
//!
//! M2 的范围：主循环、调用约定、算术 / 比较 / 分支 / 数组 / 字符串 / `print`。
//! 还没有的：GC（对象只增不减）、描述符与方法分派、错误栈回填、热重载。

use std::cell::RefCell;
use std::collections::{BinaryHeap, HashMap, VecDeque};
use std::rc::Rc;
use std::sync::Arc;

// 机器码接回解释器的那一层：`jit` 是"边跑边编"，`aot` 是"提前编好、表装进来"。
// 两者共用同一份 helper 与同一个 `jit_lookup`（ADR-046 / ADR-047）。
#[cfg(any(feature = "jit", feature = "aot"))]
mod jit;
mod column;
mod coroutine;
mod fields;
mod handle;
mod wire;
pub mod bridge;
pub use rua_bytecode::fuse;
/// 线程池任务完成后往这里投递结果的那条道（ADR-067 C 阶段的地基）。
///
/// `(handle, 结果)`：`GcRef` 可以直接跨线程传（就是个 `u64` 下标），
/// 结果本来就是 `Wire`（`Send`）。主线程在 `await` 的轮询点把它收进来、
/// 写进句柄状态 —— `await thread::spawn(...)` 因此不需要 `join` 也能醒。
pub type Completions = Arc<std::sync::Mutex<Vec<(GcRef, Result<Wire, String>)>>>;
/// 在当前单元的符号表里按全名或唯一末段名找 trait 符号。
fn find_trait_symbol(unit: &Unit, name: &str) -> Option<SymbolId> {
    if let Some(i) = unit.symbols.iter().position(|s| *s == name) {
        return Some(SymbolId(i as u32));
    }
    let short = name.rsplit("::").next().unwrap_or(name);
    let mut hit: Option<usize> = None;
    for (i, s) in unit.symbols.iter().enumerate() {
        if s.rsplit("::").next() == Some(short) {
            if hit.is_some() {
                return None; // 多个同名末段，不能用短名瞎猜
            }
            hit = Some(i);
        }
    }
    hit.map(|i| SymbolId(i as u32))
}

/// 宿主长期对象根表的一个槽。
///
/// `generation` 在首次分配、释放和复用槽位时递增；`ScriptRef` 必须同时匹配
/// 槽位下标和 generation，旧句柄才不会误指向同槽的新对象。
struct PinSlot {
    generation: u32,
    value: Option<Value>,
}

/// 一个定时器（ADR-067 §13）：到点之后把哪个句柄标成完成。
///
/// `Ord` 是**反着写**的：`BinaryHeap` 是大顶堆，而调度器每次要的是"最早到点
/// 的那个"。比较里用 `slot` 兜底，只为让顺序确定（同一刻到点的谁先都行）。
struct Timer {
    at: std::time::Instant,
    slot: u32,
    generation: u8,
}

impl PartialEq for Timer {
    fn eq(&self, o: &Self) -> bool {
        self.at == o.at && self.slot == o.slot
    }
}

impl Eq for Timer {}

impl PartialOrd for Timer {
    fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}

impl Ord for Timer {
    fn cmp(&self, o: &Self) -> std::cmp::Ordering {
        o.at.cmp(&self.at).then(o.slot.cmp(&self.slot))
    }
}
/// `execute` 为什么停下。
///
/// 这就是"真协程"和"调用即执行"的分界线：`Suspend` 是一条**从解释器主循环
/// 里出来的正常出口**，不是错误。挂起的现场（`ip` / 栈 / 帧）由驱动搬回协程。
pub enum Stop {
    /// 跑完了，带着返回值。
    Return(Value),
    /// 挂起了：它在等一个还没好的句柄，现场存在 `Vm.suspend` / `resume_ip` 里。
    Suspend,
}

/// `await` 一个值的结果。
///
/// `Blocked` **不是错误** —— 单线程协作式里"等一个没好的东西"就是挂起自己，
/// 让别的协程先跑；报错是把挂起和"你拿错了类型"混成一种情况（ADR-067）。
pub enum AwaitOut {
    /// 有值了。
    Ready(Value),
    /// 还没好：返回它在等的那个句柄。
    Blocked(Value),
}

/// 推一次协程的结果。
///
/// `Blocked` 不带值：**谁在等什么**是协程自己记着的（`waiting_on`），
/// 调度器只需要知道"这一步没推进"。早先这里挂了个 `Value`，改造后没人读它了。
enum Poll {
    Done(Value),
    Blocked,
}

/// 一次非阻塞泵送（[`Vm::pump`]）的汇总。
///
/// 宿主帧循环用：`polled` 是这次真正推进了几次协程，`finished` / `failed` 是这次
/// 跑完 / 出错的条数，`pending` 是泵完之后还没完成的协程总数（New / Running /
/// Suspended），`errors` 是这次失败的人话（`函数名: 错误`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PumpReport {
    pub polled: usize,
    pub finished: usize,
    pub failed: usize,
    pub pending: usize,
    pub errors: Vec<String>,
}

pub use coroutine::{CoroState, Coroutine, Payload};
pub use handle::JobState;
#[cfg(feature = "jit")]
pub use jit::supported as jit_supported_op;

#[cfg(feature = "jit-hooks")]
use rua_bytecode::ProfileSlot;
use rua_bytecode::builtin::decode_callee;
use rua_bytecode::liveness::SuspendPoint;
#[cfg(feature = "jit-hooks")]
use rua_bytecode::op::OP_COUNT;
use rua_bytecode::{Builtin, Const, Function, Op, Unit, host_index, is_host};
use rua_core::arena::Arena;
use rua_core::wire::Wire;
use rua_core::descriptor::ClassDescriptor;
use rua_core::dict::Dict;
use rua_core::span::SymbolId;
use rua_core::{ErrorKind, FuncRef, GcRef, Kind, RuaError, Span, Value};

/// 初始 GC 阈值。小脚本一次都触发不了，长跑脚本大约每 4096 次分配扫一次。
/// `Display` 重入的最深嵌套。撞到就退回结构渲染（`render`），不再跑脚本。
const FMT_MAX_DEPTH: u32 = 16;

/// 容器渲染的最深嵌套。超了就写 `[…]` —— 只可能出现在自引用结构里。
const CONTAINER_MAX_DEPTH: u32 = 32;

/// 初始 GC 阈值。小脚本一次都触发不了，长跑脚本大约每 4096 次分配扫一次。
const DEFAULT_GC_THRESHOLD: usize = 4096;

/// 宿主函数：拿到 VM（可以分配字符串 / 数组）和实参，返回一个值。
///
/// `Rc` 是为了在调用时把实现"克隆一份再借 `&mut self`"——借用检查器不允许
/// 从 `self.hosts` 里借出 `&dyn Fn` 的同时再把 `&mut self` 传进去。
pub type HostFn = Rc<dyn Fn(&mut Vm, &[Value]) -> Result<Value, RuaError>>;

/// `print` 的输出目的地。
///
/// 默认（`Vm::out` 为 `None`）是进程 stdout。宿主换成这个类型的一个闭包，
/// 就能把脚本输出收进日志、串口、测试缓冲区（`Vm::set_output`）。
pub type OutputSink = Box<dyn FnMut(&str)>;

/// 一个脚本对象。
///
/// 字段按 descriptor 的顺序排，名字不存：取字段就是"在 `desc.fields` 里找一个
/// 相等 `SymbolId` 的下标"，struct 字段通常个位数，线性扫比哈希快。
///
/// `desc` 是 `&'static`：descriptor 进程级，模块卸载也不释放（§6.5）。
struct Object {
    desc: &'static ClassDescriptor,
    /// 类型名（含模块前缀）。存一份是为了 `print` 不必回头找 `Unit`。
    name: &'static str,
    /// 字段少时内联在对象里，字段多在堆上 —— 见 [`fields`]。
    fields: fields::Fields,
}

/// 一个宿主对象槽（`#[rua::handle]`）。
///
/// `Rc` 而不是 `Box`：宿主可以同时持有一份（`let h = Arc::new(File)`，
/// 脚本侧只是一个引用），两边看到的是**同一个**对象，不是拷贝。这也是句柄
/// 与值投影的分水岭 —— 值投影每过一次边界就拷一份，句柄永远是同一个。
///
/// `name` 是脚本侧的类型名（`#[rua::handle]` 的 `NAME`）。存一份是为了报错和
/// `print` 不必回头查表；类型检查靠 `Any::type_id`，不靠这个名字。
struct HostSlot {
    obj: Rc<dyn std::any::Any>,
    name: &'static str,
}

/// 一个捕获了外层变量的匿名函数（ADR-082）。
/// 只有两样东西：函数下标，和一份**按值快照**的捕获环境。没有指向外层帧的
/// 引用 —— 那是"逃逸分析 + 堆提升"的另一整套题目，而脚本里绝大多数闭包
/// （排序比较器、映射函数）只活几毫秒，按值拷贝更简单也更快。
///
/// `ups` 的顺序就是被调函数帧里 `params..params+n` 那几个槽的顺序：
/// 编译期两边用同一张表生成，运行期不必再带名字。
struct Closure {
    func: u32,
    ups: Vec<Value>,
}

/// 一个活动帧。`base` 是本帧 `r0` 在值栈上的绝对下标。
#[derive(Clone, Copy, Debug)]
struct Frame {
    func: usize,
    base: u32,
    ret_ip: u32,
    ret_slot: u32,
}

/// 虚拟机。
///
/// 一个 `Vm` 独占一份堆（字符串 / 数组 arena），**不共享**：`Unit` 可以共享，
/// 堆不行 —— 共享堆就要跨线程 RC，那是 v2 的事。
pub struct Vm {
    stack: Vec<Value>,
    frames: Vec<Frame>,
    /// 字符串。用 `String` 而不是 `Arc<str>`：单线程 VM 里没有任何地方共享
    /// 一份字符串，而 `Arc<str>` 每次构造都要**多分配一次**（它需要前置的
    /// 引用计数块，不能直接接管一个 `String` 的缓冲）。脚本里 `to_string`
    /// 和拼接是热路径，这一次分配在基准里能占到一半时间。
    strings: Arena<String>,
    /// 同一段文本只进 arena 一次。
    ///
    /// **按内容去重，不能按常量下标**：`Const::Str` 的索引是函数内局部的，
    /// 两个函数的 `#3` 是两段不同的文本。
    interned: HashMap<String, GcRef>,
    arrays: Arena<Vec<Value>>,
    /// 列式容器（ADR-090）。`Value::Column` 指向这里。
    ///
    /// 单独一个 arena 而不是塞进 `arrays`：列组不是"一串 `Value`"，它是
    /// "若干条等长的 `Value` 序列"，`arrays` 的那种形状表达不了。
    columns: Arena<column::Column>,
    objects: Arena<Object>,
    /// 字典。`Dict` 自己不复制字符串，比较键时通过 [`Strings`] 回查
    /// `strings` 里的原文 —— 所以这两个字段的借用是分开的。
    dicts: Arena<Dict>,
    /// 任务 / 异步句柄（ADR-065）。`Value::Future(GcRef)` 指向这里。
    handles: Arena<crate::handle::Handle>,
    /// 宿主对象（`#[rua::handle]`）。`Value::Host(GcRef)` 指向这里。
    ///
    /// 槽里是 `Rc<dyn Any>` —— 胖指针，16 字节，塞不进 `Value` 的 8 字节载荷，
    /// 所以脚本侧只拿 `GcRef`。这也正是句柄省内存的原因：不管 Rust 对象多大，
    /// 脚本侧的 `Value` 永远是 16 字节。
    ///
    /// GC 把 `Host` 当**叶子**（里面没有 `Value` 可扫），但回收槽位时会 drop
    /// 那个 `Rc` —— 所以脚本侧最后一个引用消失后，宿主对象的 `Drop` 该跑就跑。
    ///
    /// 名字避开 `hosts`：那个字段是宿主**函数**表（`HashMap<String, Rc<Fn>>`），
    /// 两者不是一回事。
    host_slots: Arena<HostSlot>,
    /// 宿主对象的堆地址 → 槽。`share_rc` 每次都拿同一个 `Rc` 来时复用槽，
    /// 不再每次 insert 一个。GC 回收槽时同步删除（见 `collect`）。
    host_index: HashMap<usize, GcRef>,
    /// 带环境的匿名函数（ADR-082）。`Value::Closure(GcRef)` 指向这里。
    /// 捕获值跟着它一起被 GC 扫描，所以闭包本身就是一条 GC 边。
    closures: Arena<Closure>,
    /// 所有协程（ADR-067）。挂起时它们的值栈窗口存在这里，是**有出边**的 GC 根。
    coros: Vec<Coroutine>,
    /// 本实例的进程内唯一编号。句柄记下创建者的编号，取用时比对 ——
    /// `GcRef` 的 `(index, generation)` 在两个新 `Vm` 里会撞（都是 `(0, 0)`），
    /// 光靠它分不出"别人家的句柄"。
    owner: u64,
    /// 本 `Vm` 是以哪份产物启动的（ADR-066）。`None` = 宿主没交底，
    /// 这时线程池的 `spawn` 会拒绝 —— worker 必须持有一份真的 `Arc<Unit>`，
    /// 而不是一个借来的 `&Unit`（借的那个在 `run` 返回时就没了）。
    unit: Option<Arc<Unit>>,
    /// 符号名 → 下标，`attach_unit` 时建一次。
    ///
    /// 宿主侧传进来的是 `&str`（`#[rua::ty]` 生成的字段名都是字面量），
    /// descriptor 里存的却是 `SymbolId`。以前每个字段都要 `symbol(id)` 取回
    /// 字符串再比一次，一个 8 字段的 struct 一次装箱就是三十来次字符串比较；
    /// 有这张表之后先哈希一次，剩下全是 u32 比较。
    sym_index: HashMap<&'static str, SymbolId>,

    /// 脚本能看见的命令行参数（`std.env.args()`，ADR-083）。
    ///
    /// **由宿主塞进来，VM 不自己读 `std::env::args`**：`rua run a.rua x y` 里
    /// 的 `x y` 是给脚本的，而 `std::env::args` 看到的是 `rua run a.rua x y`
    /// 全部 —— VM 分不出哪段是自己的。AOT 产物则反过来，整条 argv 都是脚本的。
    args: Vec<String>,
    /// 脚本自己的位置（`std.env.script_path()`，ADR-083）。
    ///
    /// 有了它，脚本才能"按自己所在目录找资源"：`path::join(parent(script_path()), "data.csv")`。
    /// 宿主给什么就是什么 —— CLI 给输入的 `.rua` 路径，AOT 产物给 `argv[0]`；
    /// 嵌进来的宿主可以给 `None`（那就只有 `env::cwd()` 可用）。
    script_path: Option<String>,
    /// `std.process.exit(n)` 记下的退出码（ADR-083）。
    ///
    /// 不直接 `std::process::exit`：宿主里嵌一个 VM，库不该替宿主杀进程。
    /// `exit` 只把码放下、把这个调用栈展开掉，`Vm::call` 看到它就当正常结束。
    exit_code: Option<i32>,

    // ── GC（M3：标记-清除）──
    /// 上次回收之后又分配了多少个对象。
    alloc_since_gc: usize,
    /// 到多少就扫一次。回收后按存活数自适应上调。
    gc_threshold: usize,
    /// 累计回收轮数，测试和 bench 用。
    gc_runs: u64,
    /// 到了阈值、等下一个指令边界再扫。
    gc_pending: bool,
    steps: u64,

    /// 类型反馈旁表（`feature = "jit-hooks"`）：按"函数下标 → ip"索引。
    ///
    /// 为什么不放进 `Function`（ADR-004 §10.1 原写法）：`Unit` 是 `Arc` 共享的
    /// 编译产物，必须保持不可变与 `Sync`；每写一次 profile 都要原子操作或锁，
    /// 代价和收益完全不成比例。反馈本来就是**一次运行**的观察，放 `Vm` 上也
    /// 不会把两次运行的样本混在一起。JIT 起来后从 `Vm` 读，格式与 ADR 一致。
    #[cfg(feature = "jit-hooks")]
    profiles: Vec<Vec<ProfileSlot>>,

    /// 操作码直方图（`feature = "jit-hooks"`）。**动态**次数，不是静态条数。
    ///
    /// 为什么放在 `Vm` 而不是按 `Unit` 数一遍：静态条数回答不了"哪条指令真的在跑"，
    /// 而 JIT 的第一版该覆盖哪些指令，只能由动态占比决定。开关是
    /// [`Vm::set_op_stats`]：关着的时候只多一次可预测的分支，且这个分支在
    /// 默认构建里整段不存在（整个字段都在 feature 后面）。
    #[cfg(feature = "jit-hooks")]
    op_counts: [u64; OP_COUNT],
    #[cfg(feature = "jit-hooks")]
    op_stats_on: bool,

    /// 嵌套执行的"返回地板"：`frames.len()` 降到这个值就停。
    ///
    /// 只给 `run_nested` 用（动态 `Display` 要在 `print` 内部跑一段脚本）。
    /// 0 表示正常执行 —— 那时"最后一帧返回"才是结束，与 `unwind` 的旧行为一致。
    nest_floor: usize,
    /// 当前在跑的协程在 `coros` 里的下标。`None` = 跑的是普通调用（`run` /
    /// `run_nested`），挂起无处可存。
    current_coro: Option<usize>,
    /// 刚挂起时它在等哪个句柄。`Op::Await` 写、`execute` 返回后由驱动读。
    suspend: Option<Value>,
    /// 挂起那一刻的 `ip`（下一条要执行的指令）—— 恢复就从这儿续。
    resume_ip: usize,
    /// 被"让位"的调用者栈。轮到一个协程跑时，它上面那条执行流的栈会临时
    /// 挪到这里：**必须放在 Vm 字段里**，否则 GC 看不到它，那些值会被误收。
    parked: Vec<Vec<Value>>,
    /// 同上，被让位的帧栈。
    parked_frames: Vec<Vec<Frame>>,
    /// 线程池任务完成后的投递口。worker 拿的是同一份 `Arc`。
    completions: Completions,

    // ── 调度器（ADR-067 §13）──
    /// 就绪队列：**能推进**的协程，先进先出。
    ///
    /// 这就是"协作式调度"的全部机制 —— 没有抢占、没有时间片，一条协程一直跑
    /// 到它自己 `await` 住一个还没好的东西为止。FIFO 保证两个同时就绪的协程
    /// 轮着来，不是一个跑完才轮到下一个。
    ready: VecDeque<usize>,
    /// 挂起表：已经挂住、正在等某个句柄的协程。
    ///
    /// 每个 tick 线性探一遍"它等的东西好了没"。为什么不建反查表
    /// （句柄 → 等它的协程）：那要在**三处**维护（线程投递、定时器到点、
    /// 协程完成），漏一处就是永久悬挂；而等待中的协程数量在脚本里通常不到
    /// 百级，一次线性探测比维护一致性便宜。真到十万任务再换。
    waiting: Vec<usize>,
    /// 定时器：`sleep` 的到点时刻，小顶堆。
    timers: BinaryHeap<Timer>,
    /// 宿主 Future 的句柄：脚本栈上没有，只能从这里当根钉住（见 `pinned_jobs`）。
    pinned_jobs: Vec<(u64, Value)>,

    /// 宿主长期持有的脚本对象根表（见 [`Vm::pin_object_as`]）。
    ///
    /// 槽位下标 + generation 组成 [`bridge::ScriptObject`] 的可验证身份。释放只把
    /// `value` 置空并递增 generation；真正回收对象要等下一次 GC。
    pinned_objects: Vec<PinSlot>,

    /// 宿主句柄析构时投递的释放请求。`Drop` 不能借用 `&mut Vm`，所以由 VM 在
    /// 下一次安全点（GC / pin / 显式 `drain_pending_releases`）统一处理。
    pending_root_releases: Rc<RefCell<Vec<bridge::RootRelease>>>,

    /// 编译单元代际：每次 `attach_unit` 递增，旧根化句柄因此全部失效。
    unit_epoch: u64,

    /// 挂起过多少次。**只给测试和诊断用** —— 它是"这真是协程而不是同步调用"
    /// 唯一能从外面看见的证据。
    pub suspends: u64,
    /// `display_fmt` 的递归深度。`fmt` 里 `print(self)`、自引用容器都会绕回来。
    fmt_depth: u32,
    /// `print` 往哪儿写。
    ///
    /// `None` = 直接写进程 stdout（CLI 的默认）。宿主可以换掉它 —— 游戏里写
    /// 控制台、嵌入式写串口、测试里收进一个 `String`。VM 本身不假设"有标准输出"
    /// 这一件事，是 `#![no_std]` 移植的第一道坎（ADR-037）。
    out: Option<OutputSink>,
    /// 宿主函数实现表，键是 `Unit::hosts` 里的名字。
    ///
    /// 按**名字**对齐而不是按下标：同一份 `Unit` 可以拿到别的 `Vm` 上跑，
    /// 两边注册顺序不同也不会串位；某个名字缺席就是那一句报错，
    /// 不会因为错位调到别的函数上去。
    hosts: HashMap<String, HostFn>,
    /// 内建类型的方法实现：`"string" -> { "split" -> fn }`。
    ///
    /// `array` / `dict` 的方法写在 VM 里（`array_method` / `dict_method`），
    /// 因为那是语言运行时本体。`string` 的方法属于标准库（`std.string`），
    /// 由 `rua-std` 在 `install` 时挂进来 —— 这样同一份实现既能当自由函数
    /// （`string::split(s, ",")`）又能当方法（`s.split(",")`），不写两遍。
    ///
    /// 外层键用 `&'static str`：类型名就那么几个，运行时不用分配。
    /// 内层值带**显式参数个数**：宿主函数实现按位置取 `args[1]`，个数不对会
    /// 直接索引越界 panic，所以必须在调用前挡住。
    type_methods: HashMap<&'static str, HashMap<String, (usize, HostFn)>>,

    /// `type_methods` 的解析缓存：`(类型名指针, 方法名指针) -> 实现`。
    ///
    /// 两层 `HashMap` 外加一次字符串哈希，**每次调用方法都要重算一遍** ——
    /// 空方法也要 400 ns，全花在这上面。类型名和方法名在同一个 `Unit` 里是
    /// 稳定的 `&'static str`，指针身份就能当键，命中时只剩一次整数哈希。
    ///
    /// 存 `Option`：**"没有这个方法"也要缓存**。`for x in 3` 里的 `next` 每轮
    /// 都会来问一次，不缓存就每轮都漏回慢路径。`register_type_method` 会清表，
    /// 所以"先查没有、后来挂上"的情况不会卡住。
    method_cache: HashMap<(usize, usize), Option<(usize, HostFn)>>,

    /// 闭包体融合计划的缓存（ADR-088），键是函数下标。
    ///
    /// 判定是纯函数（`fuse::analyze`），但每个 `map` / `for_each` 都判一次太浪费，
    /// 所以在这里缓存一份。`Option` 是**双向缓存**："判出来不可融合"也要记住，
    /// 否则回退的闭包每帧都要重新判一遍。
    ///
    /// 不放进 `Unit`：那是可序列化的编译产物，加字段就要动 `.ruab` 镜像格式；
    /// 而融合计划完全能从字节码重新推出来，放进镜像只是把可重算的东西固化。
    fuse_cache: HashMap<usize, Option<fuse::Fused>>,

    /// `column.update(...)` 就地更新计划的缓存，键是函数下标。
    ///
    /// 和 `fuse_cache` 一样是双向缓存（"判出来不可融合"也记住），判定是纯函数
    /// `fuse::analyze_update`。两份计划分开存：`Fused` 是"每元素求值"，这里是
    /// "整批写回一个字段"，互相不能顶替。
    update_cache: HashMap<usize, Option<fuse::UpdatePlan>>,

    /// 融合快路径（批量内核 / 列式快路径 `column.map` / 列就地内核
    /// `column.update`）被走过的次数。给测试和宿主诊断用：**"融了没有"必须可观测**，
    /// 否则 `map` 变慢时没人分得清是判不出来还是判出来了没生效。
    pub fused_runs: usize,

    /// baseline JIT 的状态（ADR-046）。None = 关着（默认）、或者这台机器
    /// 起不来 ISA —— 两种情况对上层都是"没有 JIT"，不用区分。
    #[cfg(feature = "jit")]
    jit: Option<jit::Jit>,
    /// JIT 里的 native 代码要 `&Unit` 才能抛带跨度的错、读常量池。
    /// 生命周期借不进来（`run(&Unit)` 是临时借），所以存裸指针，
    /// **每次 `run` / `run_nested` / 调用落地都重设一遍**。
    #[cfg(any(feature = "jit", feature = "aot"))]
    jit_unit: *const Unit,
    #[cfg(any(feature = "jit", feature = "aot"))]
    jit_ret: Value,
    #[cfg(any(feature = "jit", feature = "aot"))]
    jit_err: Option<RuaError>,
    /// **提前编好的**函数表（AOT，ADR-047）：按函数下标寻址，`None` = 没编、
    /// 走解释器。AOT 的 exe 在 `main` 里装一次就不再变 —— 它没有"热度"，
    /// 也不需要 `Jit` 那套模块与计数。
    #[cfg(any(feature = "jit", feature = "aot"))]
    natives: Vec<Option<jit::Native>>,
    /// 表里非零项的个数。0 的时候 `jit_lookup` 连表都不用看。
    #[cfg(any(feature = "jit", feature = "aot"))]
    n_natives: usize,
}

/// 融合批次的公共目标：这一批元素共用的**方法表来源**（`ty`）和**字段表**（`desc`）。
///
/// 两个都是可选的，因为计划里可能只有调用（`|h| h.get()`，句柄也给得了 `ty`）
/// 或只有字段读（`|e| e.hp`，只需要 `desc`，普通脚本 struct 也行）。
struct FusedTarget {
    /// `None` = 计划里没有方法调用，不需要查宿主方法表。
    ty: Option<&'static str>,
    /// `None` = 计划里没有字段读。
    desc: Option<&'static crate::ClassDescriptor>,
    /// 报错用的类型名（取第一个元素的 `obj.name`，含模块前缀）。逐元素路径用的就是这个。
    owner_name: Option<&'static str>,
}

/// 批量内核里的一步，已经把"每批解析一次"的东西提前算好。
enum Prepared {
    /// 方法目标 + 实参（常量与捕获都已取值）。
    Call { hf: HostFn, args: Vec<Value> },
    /// 字段下标（在 `desc.fields` 里的位置）。
    Field(usize),
}

impl Vm {
    pub fn new() -> Self {
        Self {
            stack: Vec::with_capacity(64),
            frames: Vec::with_capacity(16),
            strings: Arena::new(),
            interned: HashMap::new(),
            arrays: Arena::new(),
            objects: Arena::new(),
            columns: Arena::new(),
            dicts: Arena::new(),
            handles: Arena::new(),
            host_slots: Arena::new(),
            host_index: HashMap::new(),
            closures: Arena::new(),
        coros: Vec::new(),
            owner: crate::handle::next_owner(),
            unit: None,
            sym_index: HashMap::new(),
            args: Vec::new(),
            script_path: None,
            exit_code: None,
            alloc_since_gc: 0,
            gc_threshold: DEFAULT_GC_THRESHOLD,
            gc_runs: 0,
            gc_pending: false,
            steps: 0,
            nest_floor: 0,
            current_coro: None,
            suspend: None,
            resume_ip: 0,
            parked: Vec::new(),
            parked_frames: Vec::new(),
            completions: Default::default(),
            ready: VecDeque::new(),
            waiting: Vec::new(),
            timers: BinaryHeap::new(),
            pinned_jobs: Vec::new(),
            pinned_objects: Vec::new(),
            pending_root_releases: Rc::new(RefCell::new(Vec::new())),
            unit_epoch: 0,
            suspends: 0,
            fmt_depth: 0,
            out: None,
            hosts: HashMap::new(),
            type_methods: HashMap::new(),
            method_cache: HashMap::new(),
            fuse_cache: HashMap::new(),
            update_cache: HashMap::new(),
            fused_runs: 0,
            #[cfg(feature = "jit-hooks")]
            profiles: Vec::new(),
            #[cfg(feature = "jit-hooks")]
            op_counts: [0; OP_COUNT],
            #[cfg(feature = "jit-hooks")]
            op_stats_on: false,
            #[cfg(feature = "jit")]
            jit: None,
            #[cfg(any(feature = "jit", feature = "aot"))]
            jit_unit: std::ptr::null(),
            #[cfg(any(feature = "jit", feature = "aot"))]
            jit_ret: Value::None,
            #[cfg(any(feature = "jit", feature = "aot"))]
            jit_err: None,
            #[cfg(any(feature = "jit", feature = "aot"))]
            natives: Vec::new(),
            #[cfg(any(feature = "jit", feature = "aot"))]
            n_natives: 0,
        }
    }

    pub fn with_capacity(stack: usize) -> Self {
        let mut vm = Self::new();
        vm.stack.reserve_exact(stack);
        vm
    }

    /// 挂一个宿主函数实现。名字要和编译期 `Compiler::with_host` 声明的完全一致。
    ///
    /// 重复注册同名函数是**替换**，不是报错：热重载 / 测试里换实现是正常操作，
    /// 而"注册两次"本身不会让任何东西变得不可解释。
    pub fn register<F>(&mut self, name: impl Into<String>, f: F)
    where
        F: Fn(&mut Vm, &[Value]) -> Result<Value, RuaError> + 'static,
    {
        self.hosts.insert(name.into(), Rc::new(f));
    }

    /// 已经是 `HostFn` 的实现直接挂上（`rua-std` 要一份实现挂两处）。
    pub fn register_rc(&mut self, name: impl Into<String>, f: HostFn) {
        self.hosts.insert(name.into(), f);
    }

    /// 某个名字有没有挂实现。嵌入方自检用。
    pub fn has_host(&self, name: &str) -> bool {
        self.hosts.contains_key(name)
    }

    /// 给内建类型挂一个方法（`s.split(",")` 这种）。
    ///
    /// 实现签名和宿主函数完全一样，**第一个实参是接收者** ——
    /// 于是 `string::split(s, sep)` 的实现可以直接当 `s.split(sep)` 用，
    /// 一份代码两种调用形式（`rua-std` 就是这么挂的）。
    ///
    /// `arity` 是**显式参数个数**（不含接收者）。实现按位置取 `args[1]`，
    /// 少传一个就是索引越界 panic，所以这个数必须和 `Args` 一致 ——
    /// `rua-std` 从 `HostDecl` 的 `params.len() - 1` 推出来，不手写。
    ///
    /// 目前只认 `"string"`：`array` / `dict` 的方法在 VM 里硬编码，
    /// 改成可注册会让主循环多一次查表，等有真实需求再动。
    pub fn register_type_method(
        &mut self,
        ty: &'static str,
        name: impl Into<String>,
        arity: usize,
        f: HostFn,
    ) {
        self.type_methods
            .entry(ty)
            .or_default()
            .insert(name.into(), (arity, f));
        // 挂上新方法后，"没有这个方法"的缓存条目就过期了。
        self.method_cache.clear();
    }

    /// 解析宿主方法：`(类型名, 方法名) -> (参数个数, 实现)`。
    ///
    /// `type_methods` 是两层 `HashMap` + 一次字符串哈希。这里用名字的**指针身份**
    /// 做缓存键，命中时只有一次整数哈希。名字在同一个 `Unit` 里是稳定的
    /// `&'static str`，指针不会变。
    fn method_entry(&mut self, ty: &'static str, who: &'static str) -> Option<(usize, HostFn)> {
        let key = (ty.as_ptr() as usize, who.as_ptr() as usize);
        if let Some(hit) = self.method_cache.get(&key) {
            return hit.clone();
        }
        let found = self
            .type_methods
            .get(ty)
            .and_then(|m| m.get(who))
            .map(|(n, f)| (*n, Rc::clone(f)));
        self.method_cache.insert(key, found.clone());
        found
    }

    /// 接管 `print` 的输出。
    ///
    /// 不给回调时写进程 stdout。宿主换了它之后 VM 里**不再有任何写 stdout 的
    /// 代码**（`print`、`Display` 的重入都走同一条路）—— 无控制台的宿主
    /// （游戏、嵌入式、测试）必须能换掉它，否则一调 `print` 就崩。
    ///
    /// 回调里拿不到 `&mut Vm`（那会和正在执行的帧撞借用）。要"边打印边读
    /// 状态"的场景不存在；真需要就先把文本收集起来，函数跑完再看。
    ///
    /// **回调收到的是"一段"，不含换行**：`println!` 那个换行是只有走 stdout
    /// 时才加的。换 sink 的宿主得自己补，否则一次 `print` 的全部输出会粘成
    /// 一行 —— `set_output(move |s| { buf.push_str(s); buf.push('\n'); })`。
    pub fn set_output<F>(&mut self, f: F)
    where
        F: FnMut(&str) + 'static,
    {
        self.out = Some(Box::new(f));
    }

    /// 恢复成直接写 stdout。
    pub fn use_stdout(&mut self) {
        self.out = None;
    }

    /// 宿主函数往里塞字符串：intern 一份，返回 `Value::Str`。
    pub fn host_string(&mut self, s: &str) -> Value {
        Value::Str(self.intern(s))
    }

    /// 告诉本 `Vm`"你是以这份产物启动的"（ADR-066）。
    ///
    /// 线程池要靠它：`spawn` 的 worker 需要一份**自己的** `Arc<Unit>`，
    /// 而 `run(&Unit)` 只是临时借。不在 `run` 之前调，`spawn` 会明确报错，
    /// 而不是拿一个可能在 `run` 返回后失效的指针去跑。
    pub fn attach_unit(&mut self, unit: Arc<Unit>) {
        // 符号表是这份产物自己的；换产物就把索引一起换掉。
        self.sym_index = unit
            .symbols
            .iter()
            .enumerate()
            .map(|(i, s)| (*s, SymbolId(i as u32)))
            .collect();
        self.unit = Some(unit);
        // 热重载/换产物：旧对象的方法下标与拓扑都不再可信，所有旧
        // `ScriptObject` 必须失效，根表也一并清空（GC 随后可回收旧对象）。
        self.unit_epoch = self.unit_epoch.wrapping_add(1);
        self.pinned_objects.clear();
        // 旧句柄还可能在未来析构并投递旧 epoch 的释放请求；这里不用清队列，
        // drain 时按 `unit_epoch` 直接忽略，避免误伤新产物同号槽。
    }

    /// 本 `Vm` 的产物（宿主没交底就是 `None`）。
    pub fn unit_arc(&self) -> Option<Arc<Unit>> {
        self.unit.clone()
    }

    /// 告诉脚本"它的命令行参数是什么"（ADR-083）。
    ///
    /// 必须在 `Vm::call` 之前调；`std.env.args()` 读的就是这里。
    pub fn set_args(&mut self, args: Vec<String>) {
        self.args = args;
    }

    /// 脚本能看见的参数（不含 `rua run` 和脚本路径本身）。
    pub fn argv(&self) -> &[String] {
        &self.args
    }

    /// 告诉 VM"脚本文件在哪儿"（`std.env.script_path()`，ADR-083）。
    ///
    /// 必须在 `Vm::call` 之前调。给 `None` 也是合法状态：嵌入宿主可以整份不给，
    /// 脚本那边读到 `None` 就只按 `env::cwd()` 走。
    pub fn set_script_path(&mut self, path: impl Into<String>) {
        self.script_path = Some(path.into());
    }

    /// 脚本自己的位置，没交底就是 `None`。
    pub fn script_path(&self) -> Option<&str> {
        self.script_path.as_deref()
    }

    /// `std.process.exit(n)` 请求的退出码，没调过就是 `None`（ADR-083）。
    ///
    /// `Vm::call` 见到它会把"提前退出"折算成正常返回，所以宿主**只看这个**：
    /// 有没有码、码是多少。CLI 把它交给 `ExitCode`，嵌入宿主可以照自己的
    /// 策略处理（记日志、拒绝、转成异常……）。
    pub fn exit_code(&self) -> Option<i32> {
        self.exit_code
    }

    /// 清掉退出码，让同一个 `Vm` 能接着跑下一段（AOT 的时间回放要用）。
    pub fn clear_exit_code(&mut self) {
        self.exit_code = None;
    }

    /// 把 `std.process.exit` 的效果记下来：只落一个码，不杀进程。
    pub fn request_exit(&mut self, code: i32) {
        self.exit_code = Some(code);
    }

    /// 往这个 `Vm` 的输出通道写一行（不带换行符）。
    ///
    /// worker 的 `print` 攒成文本，`join` 时由主线程按序补打 —— 直接在各线程
    /// 打会交错成无法阅读的一团（线程池 §5.3）。所以这里要给"替别人打一行"留个口子。
    pub fn emit_output(&mut self, s: &str) {
        // 换行只在这一支加：`set_output` 的约定是"给你一段，换行你补"，
        // 所以回调前后不能替它补 —— 补了两边就都不对称了。
        match self.out.as_mut() {
            Some(f) => f(s),
            None => println!("{s}"),
        }
    }

    /// 取 `Value::Str` 的文本。非字符串返回 `None`。
    pub fn host_text(&self, v: &Value) -> Option<&str> {
        match v {
            Value::Str(r) => self.strings.get(*r).map(String::as_str),
            _ => None,
        }
    }

    /// 宿主函数造数组。
    pub fn host_array(&mut self, items: Vec<Value>) -> Value {
        Value::Array(self.alloc_array(items))
    }

    /// 读数组元素。非数组返回 `None`。
    ///
    /// 和 [`Self::host_array`] 一对：宿主函数要处理"传进来一个数组"的实参
    /// （`std.string.join(items, sep)`）就得能读；没有这个口子，宿主只能
    /// 让脚本先把数组拆成元组传参，那等于把语言的能力搬进宿主。
    pub fn host_array_get(&self, v: &Value) -> Option<&[Value]> {
        match v {
            Value::Array(r) => self.arrays.get(*r).map(|a| a.as_slice()),
            _ => None,
        }
    }

    /// 宿主函数造字典。键只能是字符串（脚本 dict 的键就是 string）。
    ///
    /// 与 [`Self::host_array`] 对称：`HashMap` 这类容器要能进脚本，就得有一个
    /// "把 Rust 的键值对塞进去"的口子。键先 intern 再进 dict，所以同一个键在
    /// 脚本侧看到的就是同一个字符串。
    pub fn host_dict(
        &mut self,
        entries: Vec<(String, Value)>,
    ) -> Result<Value, RuaError> {
        let mut d = Dict::new();
        // 先 intern 完再借 `strings`：`Dict::insert` 要 `&Strings`，
        // 中途不能再 `&mut self`。
        let mut pairs: Vec<(GcRef, Value)> = Vec::with_capacity(entries.len());
        for (k, v) in entries {
            pairs.push((self.intern(&k), v));
        }
        {
            let strs = Strings(&self.strings);
            for (k, v) in pairs {
                d.insert(&strs, Value::Str(k), v).map_err(|_| {
                    RuaError::new(
                        ErrorKind::TypeMismatch,
                        "dict keys can only be string".to_string(),
                        Span::empty(),
                    )
                })?;
            }
        }
        Ok(Value::Dict(self.alloc_dict(d)))
    }

    /// 读字典。非 dict 返回 `None`。
    pub fn host_dict_get(&self, v: &Value) -> Option<&Dict> {
        match v {
            Value::Dict(r) => self.dicts.get(*r),
            _ => None,
        }
    }

    /// 把一个宿主对象交给脚本 —— 拿到的是**同一个**对象，不是拷贝。
    ///
    /// `#[rua::handle]` 生成的就是这一句。`name` 只用于报错和 `print`；
    /// 真正的类型检查由 `Rc<dyn Any>` 的 `downcast` 做。
    ///
    /// 解引用成 `Value::Host(GcRef)` 之后，宿主手里那份 `Rc` 和脚本手里这个
    /// 句柄是**两个**引用，计数为 2；脚本侧最后一个引用被 GC 回收时，`Rc`
    /// 掉到 1，对象还在宿主那里活着 —— 这就是句柄该有的生命周期。
    pub fn host_object(&mut self, obj: Rc<dyn std::any::Any>, name: &'static str) -> Value {
        // 句柄里带一个"哪个 VM"的标签：槽号是各 VM 自己的下标，不带标签的话
        // 同一个 `GcRef` 扔进另一个 VM 会正好落在它的某个真实槽上。
        Value::Host(self.alloc_host(HostSlot { obj, name }).with_tag(self.tag()))
    }

    /// 把一块连续 `f64` 交给脚本。
    ///
    /// 载荷和句柄一样是宿主槽里的 `Rc`，但 tag 是 `Bytes`：脚本的下标读写
    /// 直接落到 `Vec<f64>`，**不装箱、不拷贝、不造 `Value` 数组**。
    ///
    /// 这是 `bytes` 存在的全部理由：一列 1000 个 `f64` 过边界，从"16 KB 的
    /// tagged 拷贝"变成"递一个指针"，脚本里 `buf[i]` 也从数组元素取值变成
    /// 一次 `downcast` + 一次 `f64` 读。
    pub fn host_bytes(&mut self, buf: std::rc::Rc<RefCell<Vec<f64>>>) -> Value {
        Value::Bytes(
            self.alloc_host(HostSlot {
                obj: buf,
                name: "buffer",
            })
            .with_tag(self.tag()),
        )
    }

    /// 本 `Vm` 的身份标签（句柄里带的那 16 位）。
    fn tag(&self) -> u16 {
        (self.owner & 0xFFFF) as u16
    }

    /// 句柄背后的宿主对象，按具体类型取出。
    ///
    /// 拿不到的情形有四种，都算调用点的类型错了：不是句柄、句柄已失效（GC 之后
    /// 用了旧值）、属于另一个 `Vm`（标签对不上）、类型对不上。四者都返回 `None`
    /// —— 调用方（宏生成的方法体）会把它变成一条说清"期望什么、拿到什么"的错误。
    pub fn host_ref<T: 'static>(&self, v: &Value) -> Option<Rc<T>>
    where
        T: Sized,
    {
        let (Value::Host(r) | Value::Bytes(r)) = v else {
            return None;
        };
        if r.tag() != self.tag() {
            return None;
        }
        let slot = self.host_slots.get(*r)?;
        slot.obj.clone().downcast::<T>().ok()
    }

    /// 句柄背后的宿主对象，按 `dyn Any` 取（做类型名 / 诊断输出用）。
    pub fn host_any(&self, v: &Value) -> Option<&dyn std::any::Any> {
        match v {
            Value::Host(r) | Value::Bytes(r) => self.host_slots.get(*r).map(|s| s.obj.as_ref()),
            _ => None,
        }
    }

    /// 句柄在脚本侧的类型名（`print` 与报错用）。
    ///
    /// 别的 `Vm` 的句柄一律当作"不认识"：槽号是各 VM 自己的下标，说出那个名字
    /// 只会让人以为对象就在手边。
    pub fn host_name(&self, v: &Value) -> Option<&'static str> {
        match v {
            Value::Host(r) | Value::Bytes(r) if r.tag() == self.tag() => {
                self.host_slots.get(*r).map(|s| s.name)
            }
            _ => None,
        }
    }

    /// 这个句柄是不是**别的 `Vm`** 的。
    ///
    /// 专供报错用：`from_handle` 要把"跨 VM"和"类型不对"分开说，否则用户看到的
    /// 是"需要 `Counter` 句柄，拿到 `Counter`"。
    pub fn host_foreign(&self, v: &Value) -> bool {
        matches!(v, Value::Host(r) | Value::Bytes(r) if r.tag() != self.tag())
    }

    /// 已执行的指令数（诊断 / 基准用）。
    pub fn steps(&self) -> u64 {
        self.steps
    }

    /// 各 arena 的存活数：`(字符串, 数组, 对象, 字典)`。
    pub fn heap_stats(&self) -> (usize, usize, usize, usize) {
        (
            self.strings.len(),
            self.arrays.len(),
            self.objects.len(),
            self.dicts.len(),
        )
    }

    /// 已回收几轮。测试用它断言"确实扫过"。
    pub fn gc_runs(&self) -> u64 {
        self.gc_runs
    }

    /// 立刻扫一次。
    ///
    /// **标记-清除**，不是引用计数：从 `stack` 和字面量去重表出发标可达，
    /// 然后四个 arena 各自清掉没标到的。选它而不是 RC 的理由见设计文档 §7.3 ——
    /// 这里只有一句话：RC 每步指令都要加减，而这个 VM 的瓶颈恰恰是"每条指令
    /// 多少钱"；标记-清除把成本集中在一次扫描里，摊还下来更便宜，而且**环
    /// 天然能回收**（不需要 CPython 那套减法算法）。
    pub fn collect(&mut self) {
        self.drain_pending_releases();
        self.gc_runs += 1;

        let mut m_str = vec![false; self.strings.slots()];
        let mut m_arr = vec![false; self.arrays.slots()];
        let mut m_obj = vec![false; self.objects.slots()];
        let mut m_dic = vec![false; self.dicts.slots()];
        let mut m_hnd = vec![false; self.handles.slots()];
        let mut m_host = vec![false; self.host_slots.slots()];
        let mut m_clo = vec![false; self.closures.slots()];
        let mut m_col = vec![false; self.columns.slots()];

        // 根：整个寄存器栈（含已死帧留下的槽，保守但安全 —— 只会少收，
        // 不会误收），加上字面量去重表（那些字符串永远活着，否则下次加载
        // 同一个字面量会拿到失效引用）。
        let mut work: Vec<Value> = Vec::with_capacity(self.stack.len() + 32);
        work.extend(self.stack.iter().cloned());
        // 挂起的协程不在任何一条执行流上，它们的值只能从这里被看见：
        // 值栈、等待的句柄、已经跑出来的结果。漏一条，那个值就会被收掉
        // （ADR-067 §3 说的"两条硬代价"里的第一条）。
        for c in &self.coros {
            match &c.payload {
                Payload::Args(v) => work.extend(v.iter().cloned()),
                Payload::Saved { vals, .. } => work.extend(vals.iter().cloned()),
            }
            if let Some(v) = &c.waiting_on {
                work.push(v.clone());
            }
            if let Some(v) = &c.result {
                work.push(v.clone());
            }
        }
        // 正在跑协程时，被让位的那几条执行流的栈也在 `parked` 里。
        for s in &self.parked {
            work.extend(s.iter().cloned());
        }
        // 宿主 Future 的句柄：脚本栈上没有，只能从这里当根钉住（见 `pinned_jobs`）。
        for (_, v) in &self.pinned_jobs {
            work.push(v.clone());
        }
        // 宿主长期持有的脚本对象（`ScriptObject`）：同样是脚本栈上看不见的根。
        for slot in &self.pinned_objects {
            if let Some(v) = &slot.value {
                work.push(v.clone());
            }
        }
        for r in self.interned.values() {
            if let Some(b) = m_str.get_mut(r.index() as usize) {
                *b = true;
            }
        }

        while let Some(v) = work.pop() {
            match v {
                Value::Str(r) => {
                    if let Some(b) = m_str.get_mut(r.index() as usize) {
                        *b = true;
                    }
                }
                Value::Array(r) => {
                    if let Some(b) = m_arr.get_mut(r.index() as usize) {
                        if !*b {
                            *b = true;
                            if let Some(items) = self.arrays.get(r) {
                                work.extend(items.iter().cloned());
                            }
                        }
                    }
                }
                Value::Object(r) => {
                    if let Some(b) = m_obj.get_mut(r.index() as usize) {
                        if !*b {
                            *b = true;
                            if let Some(o) = self.objects.get(r) {
                                work.extend(o.fields.iter().cloned());
                            }
                        }
                    }
                }
                Value::Dict(r) => {
                    if let Some(b) = m_dic.get_mut(r.index() as usize) {
                        if !*b {
                            *b = true;
                            if let Some(d) = self.dicts.get(r) {
                                for (k, val) in d.iter() {
                                    work.push(k.clone());
                                    work.push(val.clone());
                                }
                            }
                        }
                    }
                }
                // 任务句柄：只要句柄本身可达就活着。**没有出边** —— 它装的是
                // `Wire`（与堆无关的纯数据），所以不往 work 里塞任何东西。
                Value::Future(r) => {
                    if let Some(b) = m_hnd.get_mut(r.index() as usize) {
                        *b = true;
                    }
                }
                // 宿主对象句柄：**叶子**，没有出边 —— 槽里是 `Rc<dyn Any>`，
                // 里面没有 `Value` 可扫。标记它就够了；回收槽位时会 drop `Rc`，
                // 那才是宿主对象真正被放掉的地方。
                Value::Host(r) | Value::Bytes(r) => {
                    if let Some(b) = m_host.get_mut(r.index() as usize) {
                        *b = true;
                    }
                }
                // 闭包：标记它自己，并把捕获值摊进工作队列 —— 环境里的
                // `array` / `dict` 只从这里能被看见（ADR-082）。
                Value::Closure(r) => {
                    if let Some(b) = m_clo.get_mut(r.index() as usize) {
                        if !*b {
                            *b = true;
                            if let Some(c) = self.closures.get(r) {
                                work.extend(c.ups.iter().cloned());
                            }
                        }
                    }
                }
                // 列组（ADR-090）：标记自己，把**每个格子**摊进工作队列。
                // 格子里可能是数组 / 字符串 / 对象，只从这里能被看见。
                Value::Column(r) => {
                    if let Some(b) = m_col.get_mut(r.index() as usize) {
                        if !*b {
                            *b = true;
                            if let Some(c) = self.columns.get(r) {
                                for col in &c.cols {
                                    work.extend(col.iter().cloned());
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        // 清除：先收集再删，避免边遍历边改。
        let dead: Vec<GcRef> = self
            .strings
            .iter_ids()
            .filter(|r| !m_str[r.index() as usize])
            .collect();
        for r in dead {
            self.strings.remove(r);
        }
        let dead: Vec<GcRef> = self
            .arrays
            .iter_ids()
            .filter(|r| !m_arr[r.index() as usize])
            .collect();
        for r in dead {
            self.arrays.remove(r);
        }
        let dead: Vec<GcRef> = self
            .objects
            .iter_ids()
            .filter(|r| !m_obj[r.index() as usize])
            .collect();
        for r in dead {
            self.objects.remove(r);
        }
        let dead: Vec<GcRef> = self
            .dicts
            .iter_ids()
            .filter(|r| !m_dic[r.index() as usize])
            .collect();
        for r in dead {
            self.dicts.remove(r);
        }

        let dead: Vec<GcRef> = self
            .columns
            .iter_ids()
            .filter(|r| !m_col[r.index() as usize])
            .collect();
        for r in dead {
            self.columns.remove(r);
        }

        let dead: Vec<GcRef> = self
            .handles
            .iter_ids()
            .filter(|r| !m_hnd[r.index() as usize])
            .collect();
        for r in dead {
            self.handles.remove(r);
        }

        let dead: Vec<GcRef> = self
            .host_slots
            .iter_ids()
            .filter(|r| !m_host[r.index() as usize])
            .collect();
        for r in dead {
            // 先把它在反查表里的条目删掉，再回收槽。顺序反了会留一条指向
            // 已释放槽的记录：分配器把同一地址给了新对象，那个新对象就会被
            // 错认成旧的。
            let key = self
                .host_slots
                .get(r)
                .map(|s| Rc::as_ptr(&s.obj) as *const () as usize);
            if let Some(k) = key {
                self.host_index.remove(&k);
            }
            // 这里 drop 掉 `HostSlot`，也就是放掉一个 `Rc<dyn Any>` —— 宿主对象
            // 的 `Drop` 就是在这一句跑的（如果宿主那边也没留住）。
            self.host_slots.remove(r);
        }

        let dead: Vec<GcRef> = self
            .closures
            .iter_ids()
            .filter(|r| !m_clo[r.index() as usize])
            .collect();
        for r in dead {
            self.closures.remove(r);
        }

        // 阈值自适应。注意用**槽位数**而不是存活数：`Arena` 的槽只增不减
        // （空洞留给 free list 复用），如果一次峰值之后剩下很少的活对象，
        // 按存活数定阈值会导致"几千次分配就扫一遍巨大的位图"。按槽位数定，
        // 扫描成本就与"每次分配"成正比地摊平了。
        self.gc_pending = false;
        self.alloc_since_gc = 0;
        let live = self.strings.len()
            + self.arrays.len()
            + self.objects.len()
            + self.dicts.len()
            + self.closures.len();
        let slots = self.strings.slots()
            + self.arrays.slots()
            + self.objects.slots()
            + self.dicts.slots()
            + self.closures.slots()
            + self.host_slots.slots();
        self.gc_threshold = slots.max(DEFAULT_GC_THRESHOLD);
        let _ = live;
    }

    /// 分配计数 + 触发检查。
    ///
    /// 只置 `gc_pending`，真正的扫描推迟到下一条指令之前 —— 见主循环里的
    /// 安全点注释。阈值是自适应的：一次回收之后设成"存活数 × 2"，
    /// 堆越大扫得越稀，摊还成本才稳定。
    fn tick(&mut self) {
        self.alloc_since_gc += 1;
        if self.alloc_since_gc >= self.gc_threshold {
            self.gc_pending = true;
        }
    }

    // ---- 四个分配入口：所有 `insert` 都必须走这里，否则计数器会漏 ----

    fn alloc_str(&mut self, s: &str) -> GcRef {
        self.alloc_owned(String::from(s))
    }

    /// 接管一个已有的 `String`，**不再拷贝**。`ToString` 与拼接都走这里 ——
    /// 它们手里的 `String` 是刚造出来的，复制一遍纯属浪费。
    fn alloc_owned(&mut self, s: String) -> GcRef {
        let r = self.strings.insert(s);
        self.tick();
        r
    }

    fn alloc_array(&mut self, items: Vec<Value>) -> GcRef {
        let r = self.arrays.insert(items);
        self.tick();
        r
    }

    fn alloc_object(&mut self, obj: Object) -> GcRef {
        let r = self.objects.insert(obj);
        self.tick();
        r
    }

    fn alloc_column(&mut self, c: column::Column) -> GcRef {
        let r = self.columns.insert(c);
        self.tick();
        r
    }

    fn alloc_dict(&mut self, d: Dict) -> GcRef {
        let r = self.dicts.insert(d);
        self.tick();
        r
    }

    fn alloc_host(&mut self, h: HostSlot) -> GcRef {
        // 同一个 `Rc` 只占一个槽。宿主反复把手里那一份交给脚本（每次回调都
        // 传同一个连接/计数器）时，以前每次都 insert 一个新槽，槽要等 GC
        // 才回收 —— 高频路径上那就是纯分配。
        //
        // 键取数据指针：`Rc` 的 `Clone` 共享同一块堆，指针相同；不同对象的
        // 指针可能被分配器复用，所以 GC 回收槽时必须把条目一起删掉，否则
        // 新对象会被错认成旧的。
        let key = Rc::as_ptr(&h.obj) as *const () as usize;
        if let Some(&r) = self.host_index.get(&key) {
            return r;
        }
        let r = self.host_slots.insert(h);
        self.host_index.insert(key, r);
        self.tick();
        r
    }

    fn alloc_closure(&mut self, c: Closure) -> GcRef {
        let r = self.closures.insert(c);
        self.tick();
        r
    }

    /// 把一个值渲染成 `Display` 文本。宿主打印结果、测试断言都用它。
    pub fn display_value(&self, v: &Value) -> String {
        self.display(v)
    }

    /// 按名字找函数下标。
    pub fn find(unit: &Unit, name: &str) -> Option<usize> {
        unit.functions.iter().position(|f| f.name == name)
    }

    /// 跑一个函数，返回它的返回值。
    pub fn run(&mut self, unit: &Unit, func: usize, args: Vec<Value>) -> Result<Value, RuaError> {
        let Some(entry) = unit.functions.get(func) else {
            return Err(RuaError::new(
                ErrorKind::Arity,
                format!("function index {func} does not exist"),
                Span::empty(),
            ));
        };
        if args.len() != entry.params as usize {
            return Err(RuaError::new(
                ErrorKind::Arity,
                format!(
                    "`{}` takes {} argument(s), got {}",
                    entry.name,
                    entry.params,
                    args.len()
                ),
                Span::empty(),
            ));
        }

        // 入口自己就是 `async fn`（码里含 `Await`）：直接当协程跑。
        // 判据用"码里有没有 `Op::Await`"而不是函数上的 `is_async` 标记 ——
        // `.ruab` 里没有那个字段，加它就等于升格式版本。
        // 放在动栈之前：实参还在手上，交给 `run_coro` 去铺窗口，别先写一遍。
        if entry.code.iter().any(|i| matches!(i.op, Op::Await)) {
            let idx = self.coros.len();
            self.coros.push(Coroutine::new(func, args));
            return self.drive(idx);
        }

        // 栈底留一格：入口帧的返回值写回 `stack[0]`
        self.stack.clear();
        self.stack.push(Value::None);
        self.frames.clear();
        self.ensure(entry.frame_slots as usize + 1);
        self.frames.push(Frame {
            func,
            base: 0,
            ret_ip: 0,
            ret_slot: 0,
        });
        // 参数落在 r0..argc，其余清零（约束 2）
        for (i, v) in args.into_iter().enumerate() {
            self.stack[i] = v;
        }
        for slot in entry.params as usize..entry.frame_slots as usize {
            self.stack[slot] = Value::None;
        }

        #[cfg(any(feature = "jit", feature = "aot"))]
        {
            self.jit_unit = unit as *const Unit;
            // 入口函数不等热度：CLI 往往只跑一次，等就白等。
            #[cfg(feature = "jit")]
            if let Some(j) = self.jit.as_mut() {
                j.try_compile(unit, func);
            }
            if let Some(r) = self.jit_invoke(unit, func, 0, entry.params as usize) {
                return match r {
                    Some(v) => Ok(v),
                    None => Err(self.jit_err.take().unwrap_or_else(|| {
                        RuaError::new(ErrorKind::HostError, "JIT threw but produced no error", Span::empty())
                    })),
                };
            }
        }



        match self.execute(unit, 0)? {
            Stop::Return(v) => Ok(v),
            // 走到这里是 bug：含 `Await` 的入口上面已经当协程推了，
            // 同步入口不该挂起。
            Stop::Suspend => Err(RuaError::new(
                ErrorKind::HostError,
                "the entry suspended but there is no coroutine frame (VM bug)",
                Span::empty(),
            )),
        }
    }

    /// 便捷入口：按名字调用，只接受无参函数。
    pub fn call(&mut self, unit: &Unit, name: &str) -> Result<Value, RuaError> {
        let idx = Self::find(unit, name).ok_or_else(|| {
            RuaError::new(
                ErrorKind::Arity,
                format!("entry function `{name}` was not found"),
                Span::empty(),
            )
        })?;
        // 上一轮留下的码不能带进来：否则本轮任何一个运行时错误都会被下面
        // 那句"提前退出"折成 `Ok`，把真错误吃掉。宿主读码要在 `call` 之后
        // 立刻读（CLI 与 AOT 都是这么用的）。
        self.exit_code = None;
        let r = self.run(unit, idx, Vec::new());
        // `std.process.exit(n)` 是**提前正常结束**，不是错误（ADR-083）。
        // 它沿途以错误的形式展开，只是为了让所有帧一次退干净 —— 到这儿
        // 把它折回 `Ok`：用户看到的不该是"运行时错误"，而是一个退出码。
        if self.exit_code.is_some() && r.is_err() {
            return Ok(Value::None);
        }
        r
    }

    /// 探一次 `await`：有值就 `Ready`，没好就 `Blocked`（**不是错误**）。
    ///
    /// **只探不推。** 老版本在这里顺手 `poll_coro` 了等待对象，结果是"谁 await
    /// 谁就把对方跑到完"，两个协程永远不可能交替推进 —— 那不是协程，是加了
    /// 断点的同步调用。谁该跑由调度器决定（见 [`Vm::drive`]）。
    ///
    /// 三条路：
    /// - **协程**：完成了取结果，还在跑/还挂着就 `Blocked`；
    /// - **线程池任务**：`Done` 就取，`Pending` 就 `Blocked`；
    /// - **定时器**：到点后与已完成的 `Future` 一样，直接拆包。
    fn probe_await(&mut self, v: &Value) -> Result<AwaitOut, RuaError> {
        if let Some(coro) = self.coro_index(v) {
            let c = &self.coros[coro];
            return match c.state {
                CoroState::Done => Ok(AwaitOut::Ready(c.result.clone().unwrap_or(Value::None))),
                CoroState::Failed => Err(RuaError::new(
                    ErrorKind::HostError,
                    format!("coroutine failed: {}", c.fail.clone().unwrap_or_default()),
                    Span::empty(),
                )),
                _ => Ok(AwaitOut::Blocked(v.clone())),
            };
        }
        match self.job_state(v)?.clone() {
            JobState::Done(w) => Ok(AwaitOut::Ready(self.from_wire(&w)?)),
            JobState::Pending => {
                // worker 可能刚跑完：收一遍投递再判一次，`await` 才不用等 `join`。
                self.drain_completions();
                match self.job_state(v)?.clone() {
                    JobState::Done(w) => Ok(AwaitOut::Ready(self.from_wire(&w)?)),
                    JobState::Failed(m) => Err(RuaError::new(
                        ErrorKind::HostError,
                        format!("task failed: {m}"),
                        Span::empty(),
                    )),
                    _ => Ok(AwaitOut::Blocked(v.clone())),
                }
            }
            JobState::Failed(m) => Err(RuaError::new(
                ErrorKind::HostError,
                format!("task failed: {m}"),
                Span::empty(),
            )),
        }
    }
    /// 把一个 `Future` 推到有值（宿主侧 / 测试用的"阻塞版 `await`"）。
    ///
    /// 和脚本里的 `await` 区别只有一个：这里没有协程可挂，所以**等不到就报错**
    /// 而不是把当前执行流挂起来（单线程 executor 自己等自己 = 死锁）。
    pub fn await_value(&mut self, v: &Value) -> Result<Value, RuaError> {
        match self.probe_await(v)? {
            AwaitOut::Ready(x) => Ok(x),
            AwaitOut::Blocked(h) => match self.coro_index(&h) {
                // 等的是协程：推它到完（那是宿主线程在等，不是协程在等）
                Some(c) => self.drive(c),
                None => Err(RuaError::new(
                    ErrorKind::HostError,
                    "the task has not finished: join it before reading the result",
                    Span::empty(),
                )),
            },
        }
    }

    /// worker 往哪儿投递结果：`thread::spawn` 在提交时拿一份走。
    pub fn completions(&self) -> Completions {
        Arc::clone(&self.completions)
    }

    /// 把投递来的结果写进各自的句柄状态。
    ///
    /// 只在 `await` 的轮询点调：那是唯一需要"任务好了没"的地方，
    /// 别把它挂进主循环（一次锁换不来什么）。
    fn drain_completions(&mut self) {
        let list: Vec<(GcRef, Result<Wire, String>)> = {
            let mut q = match self.completions.lock() {
                Ok(q) => q,
                Err(p) => p.into_inner(),
            };
            std::mem::take(&mut *q)
        };
        for (r, res) in list {
            let v = Value::Future(r);
            let st = match res {
                Ok(w) => JobState::Done(w),
                Err(m) => JobState::Failed(m),
            };
            let _ = self.set_job_state(&v, st);
        }
    }
    /// 这个函数是不是 `async fn`（码里含 `await`；与 [`Vm::run`] 的入口判据一致）。
    ///
    /// 宿主用它决定"这个钩子该 `run` 还是该 `spawn_coro` + 每帧 `pump`"。
    pub fn is_async_fn(unit: &Unit, func: usize) -> bool {
        unit.functions
            .get(func)
            .is_some_and(|f| f.code.iter().any(|i| matches!(i.op, Op::Await)))
    }

    /// 宿主帧循环专用：提交一个协程任务但**不推进**（非阻塞）。
    ///
    /// 与脚本里调 `async fn` 的区别：
    /// - 脚本里 `let h = f()` 是惰性建对象；这里直接排进就绪队列，表示"宿主提交了一个任务"。
    /// - 返回的是 `coros` 下标而不是 `Future` 句柄：宿主不把句柄搬进脚本作用域，
    ///   也不会因为句柄被 GC 收走而丢任务。状态用 [`Vm::coro_state`] / [`Vm::coro_failure`] 查。
    ///
    /// 普通同步函数也能提交（跑在协程里、返回即完成）；只有 `async fn` 才可能挂起。
    /// 需要先 `attach_unit`（`run_coro` 要从产物取 `frame_slots` 与挂起点描述）。
    pub fn spawn_coro(&mut self, func: usize, args: Vec<Value>) -> Result<usize, RuaError> {
        let unit = self.unit.clone().ok_or_else(|| {
            RuaError::new(
                ErrorKind::HostError,
                "spawn_coro requires the artifact: call Vm::attach_unit first",
                Span::empty(),
            )
        })?;
        let entry = unit.functions.get(func).ok_or_else(|| {
            RuaError::new(
                ErrorKind::Arity,
                format!("function index {func} does not exist"),
                Span::empty(),
            )
        })?;
        if args.len() != entry.params as usize {
            return Err(RuaError::new(
                ErrorKind::Arity,
                format!(
                    "`{}` takes {} argument(s), got {}",
                    entry.name,
                    entry.params,
                    args.len()
                ),
                Span::empty(),
            ));
        }
        let idx = self.coros.len();
        self.coros.push(Coroutine::new(func, args));
        self.enqueue(idx);
        Ok(idx)
    }

    /// 协程状态（下标来自 [`Vm::spawn_coro`]）。
    pub fn coro_state(&self, idx: usize) -> Option<CoroState> {
        self.coros.get(idx).map(|c| c.state)
    }

    /// 协程失败原因（没有失败 / 还在跑返回 `None`）。
    pub fn coro_failure(&self, idx: usize) -> Option<&str> {
        self.coros.get(idx).and_then(|c| c.fail.as_deref())
    }

    /// 还没跑完（New / Running / Suspended）的协程数。
    pub fn pending_coros(&self) -> usize {
        self.coros
            .iter()
            .filter(|c| c.resumable() || matches!(c.state, CoroState::Running))
            .count()
    }

    /// **非阻塞**推进就绪协程，最多 poll `budget` 次（宿主帧循环用，ADR-067 §13）。
    ///
    /// 与 [`Vm::drive`] 的区别：**不睡、不等外部进展、不判死锁** —— 没活干就返回。
    /// 就绪队列与挂起表**跨调用保留**，所以宿主必须每帧调（例如 `pump(64)`）；
    /// 一次调用里被唤醒的父协程也会在本次预算内继续推进。
    ///
    /// `budget = 0` 只做清扫（收线程投递、让到点定时器完成、唤醒等到了的协程），
    /// 一个协程也不推。
    pub fn pump(&mut self, budget: usize) -> PumpReport {
        let mut rep = PumpReport::default();
        loop {
            self.drain_completions();
            self.expire_timers();
            if let Err(e) = self.wake_waiters() {
                rep.errors.push(e.message);
                break;
            }
            if rep.polled >= budget {
                break;
            }
            let Some(i) = self.ready.pop_front() else { break };
            if i >= self.coros.len() {
                continue;
            }
            self.coros[i].queued = false;
            if !self.coros[i].resumable() {
                continue;
            }
            rep.polled += 1;
            match self.poll_coro(i) {
                Ok(Poll::Done(_)) => rep.finished += 1,
                Ok(Poll::Blocked) => {
                    // 兜底：若等待对象此刻还没好（正常不会从就绪队列里出来），
                    // 放回挂起表，别让任务静默丢失。
                    if self.coros[i].waiting_on.is_some() && !self.waiting.contains(&i) {
                        self.waiting.push(i);
                    }
                }
                Err(e) => {
                    rep.failed += 1;
                    let name = self
                        .unit
                        .as_ref()
                        .and_then(|u| u.functions.get(self.coros[i].func))
                        .map(|f| f.name.as_str())
                        .unwrap_or("?");
                    rep.errors.push(format!("{name}: {}", e.message));
                }
            }
        }
        rep.pending = self.pending_coros();
        rep
    }

    /// 宿主创建一个跨帧挂起的 Future（`task::sleep` / 资产 / 网络请求桥用）。
    ///
    /// 返回 `(宿主句柄 id, 脚本可见的 Future 值)`：脚本侧照常 `await`，宿主拿着 `id`
    /// 在条件满足时调 [`Vm::resolve_host_job`] / [`Vm::fail_host_job`]。
    /// 句柄由 `pinned_jobs` 作为 GC 根钉住，直到 resolve/fail 才释放——
    /// 宿主只存 `id` 不存 `Value`，句柄也不会因为脚本栈上暂时没有引用被收走。
    pub fn new_host_job(&mut self) -> (u64, Value) {
        // 进程内全局唯一（`docs/89`）：宿主可能跨 `Vm` 重建（热重载/切场景）异步持有旧 job id，
        // 若每个 Vm 都从 1 起编号，旧结局落到新 Vm 上会误结算一个碰巧同号的新 Future。
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let v = self.new_job(JobState::Pending);
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.pinned_jobs.push((id, v.clone()));
        (id, v)
    }

    /// 完成一个宿主 Future：结果按 `Wire` 存进句柄，等它的协程在下一次洗牌时被唤醒。
    ///
    /// 重复 resolve / 不存在的 id 返回 `HostError`（不 panic）。
    pub fn resolve_host_job(&mut self, id: u64, value: Value) -> Result<(), RuaError> {
        let pos = self
            .pinned_jobs
            .iter()
            .position(|(i, _)| *i == id)
            .ok_or_else(|| {
                RuaError::new(
                    ErrorKind::HostError,
                    format!("host job {id} is not pending (already resolved or unknown)"),
                    Span::empty(),
                )
            })?;
        let (_, handle) = self.pinned_jobs.remove(pos);
        let w = self.to_wire(&value)?;
        self.set_job_state(&handle, JobState::Done(w))
    }

    /// 让宿主 Future 以失败结束：`await` 它时抛出 `task failed: {msg}`。
    pub fn fail_host_job(&mut self, id: u64, msg: impl Into<String>) -> Result<(), RuaError> {
        let pos = self
            .pinned_jobs
            .iter()
            .position(|(i, _)| *i == id)
            .ok_or_else(|| {
                RuaError::new(
                    ErrorKind::HostError,
                    format!("host job {id} is not pending (already resolved or unknown)"),
                    Span::empty(),
                )
            })?;
        let (_, handle) = self.pinned_jobs.remove(pos);
        self.set_job_state(&handle, JobState::Failed(msg.into()))
    }

    /// 还没完成的宿主 Future 数。
    pub fn pending_host_jobs(&self) -> usize {
        self.pinned_jobs.len()
    }

    /// 推一次协程：让它跑到"返回"或"挂起"，然后把现场原样收回去。
    ///
    /// 换入换出的不是优化，是必需：协程有自己的值栈和帧栈，跑它的时候
    /// `Vm.stack` / `Vm.frames` 必须指向**它**那份。被让位的那份推到
    /// `parked` 里 —— 只能放 Vm 字段，放局部变量里 GC 就看不见了。
    fn poll_coro(&mut self, idx: usize) -> Result<Poll, RuaError> {
        match self.coros[idx].state {
            CoroState::Done => {
                return self.coros[idx].result.clone().map(Poll::Done).ok_or_else(|| {
                    RuaError::new(ErrorKind::HostError, "the coroutine finished but produced no result", Span::empty())
                });
            }
            CoroState::Failed => {
                return Err(RuaError::new(
                    ErrorKind::HostError,
                    "this coroutine already failed and cannot be resumed",
                    Span::empty(),
                ));
            }
            CoroState::Running => {
                return Err(RuaError::new(
                    ErrorKind::HostError,
                    "the coroutine is running (this state should be impossible single-threaded)",
                    Span::empty(),
                ));
            }
            CoroState::Suspended => {
                let Some(w) = self.coros[idx].waiting_on.clone() else {
                    // 没有等待对象 = 现场已经就绪（入口收编成协程时是这样）：
                    // 直接接着跑，不用等谁。
                    self.coros[idx].state = CoroState::Running;
                    return self.run_coro(idx);
                };
                match self.probe_await(&w)? {
                    AwaitOut::Ready(_) => {
                        // 等的东西好了：从上次的 `ip` 续跑，那条 `Await` 会自己写槽。
                        self.coros[idx].state = CoroState::Running;
                        self.coros[idx].waiting_on = None;
                    }
                    AwaitOut::Blocked(_) => return Ok(Poll::Blocked),
                }
            }
            CoroState::New => {
                // 窗口在 `run_coro` 里现开，这里只改状态。
                self.coros[idx].state = CoroState::Running;
            }
        }

        self.run_coro(idx)
    }

    /// 推一次协程：**现开**一个窗口 → 跑 → 把还活着的那几格收走。
    ///
    /// 无栈的要点在这里：跑之前按 `frame_slots` 开窗口（不是搬整条栈），
    /// 挂起时只把 `SuspendPoint.live` 指的那几格存回 `payload`，窗口整个丢掉。
    /// 恢复时按原槽号写回同一个位置 —— 槽号是编译期常量，所以位置不会错。
    fn run_coro(&mut self, idx: usize) -> Result<Poll, RuaError> {
        let unit = self.unit.clone().ok_or_else(|| {
            RuaError::new(
                ErrorKind::HostError,
                "an entry containing `await` must be driven as a coroutine; hand over the artifact first with `Vm::attach_unit(Arc::clone(&unit))`",
                Span::empty(),
            )
        })?;
        let func = self.coros[idx].func;
        let entry = unit.functions.get(func).ok_or_else(|| {
            RuaError::new(
                ErrorKind::Arity,
                format!("function index {func} does not exist"),
                Span::empty(),
            )
        })?;
        let n_slots = entry.frame_slots as usize;

        // 铺窗口：`Args` 落在 `r0..argc`；`Saved` 按原槽号写回。
        // 末尾多留一格给返回值（和 `run` 的布局一致：约束 2）。
        let mut window = vec![Value::None; n_slots + 1];
        match &self.coros[idx].payload {
            Payload::Args(args) => {
                if args.len() != entry.params as usize {
                    return Err(RuaError::new(
                        ErrorKind::Arity,
                        format!(
                            "`{}` takes {} argument(s), got {}",
                            entry.name,
                            entry.params,
                            args.len()
                        ),
                        Span::empty(),
                    ));
                }
                for (i, v) in args.iter().enumerate() {
                    if i < window.len() {
                        window[i] = v.clone();
                    }
                }
            }
            Payload::Saved { slots, vals } => {
                for (s, v) in slots.iter().zip(vals.iter()) {
                    let k = *s as usize;
                    if k < window.len() {
                        window[k] = v.clone();
                    }
                }
            }
        }

        let start_ip = self.coros[idx].ip as usize;
        self.parked.push(std::mem::replace(&mut self.stack, window));
        self.parked_frames.push(std::mem::replace(
            &mut self.frames,
            vec![Frame {
                func,
                base: 0,
                ret_ip: 0,
                ret_slot: 0,
            }],
        ));
        let prev_nest = std::mem::replace(&mut self.nest_floor, 0);
        let prev_coro = std::mem::replace(&mut self.current_coro, Some(idx));

        let out = self.execute(&unit, start_ip);

        // 窗口此刻在 `self.stack` 里（可能被 `ensure` / `run_nested` 撑长过）：
        // 先把它整个接下来，再把调用者那份换回去。
        let window_back = std::mem::replace(&mut self.stack, self.parked.pop().unwrap_or_default());
        let _ = std::mem::replace(&mut self.frames, self.parked_frames.pop().unwrap_or_default());
        self.nest_floor = prev_nest;
        self.current_coro = prev_coro;

        match out {
            Err(e) => {
                self.coros[idx].state = CoroState::Failed;
                // 留一份人话：推它的那个已经拿着 `Err` 走了，等它的协程
                // 还得从这儿读出"为什么没好"。
                self.coros[idx].fail = Some(e.to_string());
                Err(e)
            }
            Ok(Stop::Return(v)) => {
                // 协程体的 `Return` 已经过 `MakeFuture`：掏结果，别再包一层。
                let val = match &v {
                    Value::Future(_) => {
                        let w = self.job_take(&v)?;
                        self.from_wire(&w)?
                    }
                    other => other.clone(),
                };
                self.coros[idx].state = CoroState::Done;
                self.coros[idx].result = Some(val.clone());
                Ok(Poll::Done(val))
            }
            Ok(Stop::Suspend) => {
                let h = self.suspend.take().ok_or_else(|| {
                    RuaError::new(ErrorKind::HostError, "suspended without recording what it waits on", Span::empty())
                })?;
                let ip = self.resume_ip;
                // 编译期就算好了（ADR-067 §11）：直接用。
                // 空的只有两种可能 —— 这个函数没有 `await`（那它不可能挂起），
                // 或者是老镜像（镜像还没序列化这段）：现算一次兜底。
                let computed;
                let desc: &[SuspendPoint] = if unit.functions[func].suspend.is_empty() {
                    computed = rua_bytecode::liveness::suspend_points(&unit.functions[func]);
                    &computed
                } else {
                    &unit.functions[func].suspend
                };
                let pt = desc
                    .iter()
                    .find(|p| p.ip as usize == ip)
                    .ok_or_else(|| {
                        RuaError::new(
                            ErrorKind::HostError,
                            format!("no suspend point at ip={ip:#x} in the live-slot descriptor"),
                            Span::empty(),
                        )
                    })?;
                let slots = pt.live.clone();
                let vals: Vec<Value> = slots
                    .iter()
                    .map(|s| window_back.get(*s as usize).cloned().unwrap_or(Value::None))
                    .collect();
                self.coros[idx].payload = Payload::Saved { slots, vals };
                self.coros[idx].ip = ip as u32;
                self.coros[idx].resume_state = pt.state;
                self.coros[idx].waiting_on = Some(h.clone());
                self.coros[idx].state = CoroState::Suspended;
                // 挂起表是调度器的"待观察名单"：它每个 tick 扫这张表，
                // 等的东西好了就把这个协程排回就绪队列（ADR-067 §13）。
                self.waiting.push(idx);
                Ok(Poll::Blocked)
            }
        }
    }

    /// 诊断：每个协程挂起时存了几个值、状态号多少。
    ///
    /// 只给测试和 debug 用 —— 它是"这真是无栈"唯一能从外面看见的证据：
    /// 它应当**小于**那个函数的 `frame_slots`，否则就是又搬回整条栈了。
    pub fn coro_snapshots(&self) -> Vec<(usize, u32)> {
        self.coros
            .iter()
            .filter_map(|c| match &c.payload {
                Payload::Saved { slots, .. } => Some((slots.len(), c.resume_state)),
                Payload::Args(_) => None,
            })
            .collect()
    }

    /// 单线程协作式执行器（ADR-067 §13）：一直推到 `idx` 有值。
    ///
    /// 一个 tick 四步，顺序不能换：
    ///
    /// 1. **收线程池的投递** —— 那是唯一"别的线程改了我这边状态"的入口；
    /// 2. **让到点的定时器完成**；
    /// 3. **把挂起表里等到东西的协程挪进就绪队列**；
    /// 4. **推一个就绪的**，它要么完成、要么又挂回去。
    ///
    /// 就绪队列空了还能等（定时器 / 线程任务），就睡一小会儿再看；
    /// 只剩协程互相等（谁都等不到谁）就是死锁 —— 直接报错，不转圈。
    fn drive(&mut self, idx: usize) -> Result<Value, RuaError> {
        // 一次 `drive` 就是一次完整调度：上一轮的残留不清会串味。
        self.ready.clear();
        self.waiting.clear();
        for c in self.coros.iter_mut() {
            c.queued = false;
        }
        self.enqueue(idx);

        let started = std::time::Instant::now();
        loop {
            self.drain_completions();
            self.expire_timers();
            self.wake_waiters()?;

            if let Some(i) = self.ready.pop_front() {
                self.coros[i].queued = false;
                match self.poll_coro(i)? {
                    // 根协程完成就是整个 `run` 的结果；别的完成就退出队列。
                    Poll::Done(v) if i == idx => return Ok(v),
                    Poll::Done(_) | Poll::Blocked => {}
                }
                continue;
            }

            if !self.has_external_progress() {
                return Err(self.deadlock());
            }
            std::thread::sleep(self.next_nap());
            if started.elapsed() > std::time::Duration::from_secs(60) {
                return Err(RuaError::new(
                    ErrorKind::HostError,
                    "still not done after 60 seconds: is the task stuck?",
                    Span::empty(),
                ));
            }
        }
    }

    /// 死锁文案。带上是哪些协程在等 —— 只报"死锁"等于让人自己猜。
    fn deadlock(&self) -> RuaError {
        let mut names: Vec<&str> = self
            .waiting
            .iter()
            .map(|i| match self.unit.as_ref() {
                Some(u) => u.functions[self.coros[*i].func].name.as_str(),
                None => "?",
            })
            .collect();
        names.sort_unstable();
        names.dedup();
        RuaError::new(
            ErrorKind::HostError,
            format!(
                "coroutines wait on each other and none can advance (deadlock): {}",
                if names.is_empty() {
                    "no coroutine is suspended".to_string()
                } else {
                    names.join(" / ")
                }
            ),
            Span::empty(),
        )
    }

    /// 排进就绪队列。**幂等**：已经在队列里就不重复排。
    fn enqueue(&mut self, idx: usize) {
        if self.coros[idx].queued {
            return;
        }
        self.coros[idx].queued = true;
        self.ready.push_back(idx);
    }

    /// 到点的定时器把对应句柄标成完成（`Done(None)`：`sleep` 没有返回值）。
    fn expire_timers(&mut self) {
        let now = std::time::Instant::now();
        while let Some(t) = self.timers.peek() {
            if t.at > now {
                break;
            }
            let t = self.timers.pop().expect("just peeked");
            let r = GcRef::new(t.slot, t.generation);
            // 句柄可能已经被 GC 收走（脚本把 Future 丢了）：那不是错误，跳过。
            if self.handles.get(r).is_some() {
                let _ = self.set_job_state(&Value::Future(r), JobState::Done(Wire::None));
            }
        }
    }

    /// 扫一遍挂起表：等到了的排进就绪队列，没等到的留着。
    ///
    /// 顺带处理一种隐式依赖：父协程在等一个**还没跑过**的子协程（`New`）——
    /// 那是"没人推它"而不是"它在跑"，把它也排进去，否则父子俩一起永久卡住。
    ///
    /// 这也正是**惰性**的落点：`let h = f()` 只建协程、`f` 一行都没跑，
    /// 直到有人 `await h`，它才被排进队列真的开跑。
    fn wake_waiters(&mut self) -> Result<(), RuaError> {
        let pending = std::mem::take(&mut self.waiting);
        let mut keep = Vec::with_capacity(pending.len());
        for i in pending {
            let Some(h) = self.coros[i].waiting_on.clone() else {
                // 没有等待对象 = 现场已经就绪，直接排回去。
                self.enqueue(i);
                continue;
            };
            match self.probe_await(&h)? {
                AwaitOut::Ready(_) => {
                    self.coros[i].waiting_on = None;
                    self.enqueue(i);
                }
                AwaitOut::Blocked(_) => {
                    if let Some(c) = self.coro_index(&h)
                        && matches!(self.coros[c].state, CoroState::New)
                    {
                        self.enqueue(c);
                    }
                    keep.push(i);
                }
            }
        }
        self.waiting = keep;
        Ok(())
    }

    /// 除了协程之间互相等，还有没有别的东西会改变状态（有就得接着等）。
    fn has_external_progress(&self) -> bool {
        if !self.timers.is_empty() {
            return true;
        }
        self.waiting.iter().any(|i| {
            self.coros[*i]
                .waiting_on
                .as_ref()
                .is_some_and(|h| self.coro_index(h).is_none())
        })
    }

    /// 这一觉醒多久：到下一个定时器，但不睡超过 200µs。
    ///
    /// 200µs 是**线程池任务的轮询间隔**（那边完成时没有通知机制）；
    /// 没有线程任务在等时就能一路睡到定时器，`sleep(100)` 不该醒五百次。
    fn next_nap(&self) -> std::time::Duration {
        let poll = std::time::Duration::from_micros(200);
        let waiting_thread = self.waiting.iter().any(|i| {
            self.coros[*i]
                .waiting_on
                .as_ref()
                .is_some_and(|h| self.coro_index(h).is_none())
        });
        match self.timers.peek() {
            Some(t) => {
                let d = t.at.saturating_duration_since(std::time::Instant::now());
                if waiting_thread {
                    d.min(poll)
                } else {
                    d
                }
            }
            None => poll,
        }
    }

    /// 造一个"到点就完成"的 `Future`（`std.time.sleep`，ADR-067 §13）。
    ///
    /// 值仍是 `Future`：脚本侧 `await sleep(10)` 和 `await f()` 长得一样、
    /// 类型也一样（`any`）。定时器**不进线程池** —— 睡的是调度器，不是线程。
    pub fn new_timer(&mut self, ms: i64) -> Value {
        let ms = ms.max(0) as u64;
        let at = std::time::Instant::now() + std::time::Duration::from_millis(ms);
        let v = self.new_job(JobState::Pending);
        let (slot, generation) = match &v {
            Value::Future(r) => (r.index(), r.generation()),
            _ => unreachable!("new_job always yields a Future"),
        };
        self.timers.push(Timer { at, slot, generation });
        v
    }
    /// 这个值背后是不是一个协程？是就给出它在 `coros` 里的下标。
    ///
    /// 只认**本 Vm 自己**建的句柄：别的 Vm 的 `GcRef` 在这里根本不可信。
    fn coro_index(&self, v: &Value) -> Option<usize> {
        let Value::Future(r) = v else { return None };
        self.handles.get(*r).and_then(|h| h.coro)
    }
    fn ensure(&mut self, slots: usize) {
        if self.stack.len() < slots {
            self.stack.resize(slots, Value::None);
        }
    }

    /// 在当前执行流**之上**跑一个函数，返回它的返回值。
    ///
    /// 和 [`Vm::run`] 的区别：**不清栈、不清帧**。当前帧的局部变量仍在 `stack`
    /// 上，所以 GC 扫描不会把它们当成垃圾 —— 这是"重入"能安全的最关键一条
    /// （先 `mem::take` 走整个栈再跑，等于把这些值从根集合里摘掉）。
    ///
    /// 用途只有一个：`print(obj)` 要调对象的 `fmt`。静态类型已知时 emit 直接生成
    /// `Call`；静态类型是 `any` 时只能在运行期补这一跳。
    ///
    /// `ups` 是闭包的捕获环境（ADR-082）：铺在被调帧参数之后的槽里。直接传
    /// 函数下标的地方（`fmt`、内建方法回调）一律给空切片。
    ///
    /// `args` 是**切片**而不是 `Vec`：内建方法（`map` / `filter` / `reduce` …）
    /// 每元素调一次这个入口，`vec![it]` 就是每元素一次堆分配 —— 一批 20 万元素
    /// 就是 20 万次。切片让调用方在自己栈上摆参数，一次分配没有。
    fn run_nested(
        &mut self,
        unit: &Unit,
        func: usize,
        ups: &[Value],
        args: &[Value],
    ) -> Result<Value, RuaError> {
        let Some(entry) = unit.functions.get(func) else {
            return Err(RuaError::new(
                ErrorKind::Arity,
                format!("function index {func} does not exist"),
                Span::empty(),
            ));
        };
        if args.len() != entry.params as usize {
            return Err(RuaError::new(
                ErrorKind::Arity,
                format!(
                    "`{}` takes {} argument(s), got {}",
                    entry.name,
                    entry.params,
                    args.len()
                ),
                Span::empty(),
            ));
        }

        let base = self.stack.len();
        let floor = self.frames.len();
        self.ensure(base + entry.frame_slots as usize);
        for slot in base..(base + entry.frame_slots as usize) {
            self.stack[slot] = Value::None;
        }
        for (i, v) in args.iter().enumerate() {
            self.stack[base + i] = v.clone();
        }
        // 捕获环境紧跟在参数后面，和 `op_call_dyn` 的铺法完全一致 ——
        // 两处对不上就是"闭包在 `map` 里能跑、在自己调的时候读错格"。
        debug_assert!(ups.len() <= entry.frame_slots as usize - entry.params as usize);
        for (i, v) in ups.iter().enumerate() {
            self.stack[base + entry.params as usize + i] = v.clone();
        }

        let prev_floor = self.nest_floor;
        self.nest_floor = floor;
        #[cfg(any(feature = "jit", feature = "aot"))]
        {
            self.jit_unit = unit as *const Unit;
        }
        self.frames.push(Frame {
            func,
            base: base as u32,
            ret_ip: 0,
            ret_slot: base as u32,
        });
        let out = self.execute(unit, 0);
        // 出错时帧可能没弹干净：清到调用前的深度，再收回栈
        while self.frames.len() > floor {
            self.frames.pop();
        }
        self.nest_floor = prev_floor;
        self.stack.truncate(base);
        match out? {
            Stop::Return(v) => Ok(v),
            // 这里挂起等于"没法挂"：调用者是宿主（`print` 里调 `fmt`），
            // 没有协程可以挂，也没有执行器会回来推它。
            Stop::Suspend => Err(RuaError::new(
                ErrorKind::HostError,
                "a host-driven call cannot `await` something that is not ready",
                Span::empty(),
            )),
        }
    }

    // ── 宿主长期持有的脚本对象（ScriptObject / ScriptView 协议）──────

    fn stale_ref(&self, msg: impl Into<String>) -> RuaError {
        RuaError::new(ErrorKind::StaleObject, msg.into(), Span::empty())
    }

    /// 处理最后一个 `ScriptObject` 副本析构时投递的释放请求。
    ///
    /// `Drop` 不能借用 `&mut Vm`，所以这里只消费共享队列；VM 在
    /// `collect` / `pin_object` / `call_script` 等入口调用。旧 epoch 或
    /// VM id 不匹配的请求直接丢弃，绝不释放新产物复用出来的同号槽。
    fn drain_pending_releases(&mut self) {
        let mut queue = self.pending_root_releases.borrow_mut();
        if queue.is_empty() {
            return;
        }
        let releases = std::mem::take(&mut *queue);
        for req in releases {
            if req.vm_id != self.owner || req.unit_epoch != self.unit_epoch {
                continue;
            }
            if let Some(slot) = self.pinned_objects.get_mut(req.root as usize) {
                if slot.generation == req.generation && slot.value.is_some() {
                    slot.value = None;
                    slot.generation = slot.generation.wrapping_add(1);
                }
            }
        }
    }

    /// 检查句柄仍属于本 VM、当前产物代际，且根表槽位未被释放/复用。
    pub(crate) fn resolve_script_ref(&self, r: &bridge::ScriptRef) -> Result<Value, RuaError> {
        if r.vm_id != self.owner {
            return Err(self.stale_ref(
                "script reference belongs to another VM (VM ids differ)",
            ));
        }
        if r.unit_epoch != self.unit_epoch {
            return Err(self.stale_ref(
                "script reference is stale: the VM was reattached to another unit",
            ));
        }
        let unit = self.unit.as_ref().ok_or_else(|| {
            RuaError::new(
                ErrorKind::HostError,
                "the VM has no attached unit (`attach_unit` was never called)".to_string(),
                Span::empty(),
            )
        })?;
        if !Arc::ptr_eq(&r.unit, unit) {
            return Err(self.stale_ref(
                "script reference is stale: it belongs to a different unit",
            ));
        }
        let slot = self.pinned_objects.get(r.root as usize).ok_or_else(|| {
            self.stale_ref("script reference slot does not exist")
        })?;
        if slot.generation != r.generation {
            return Err(self.stale_ref(
                "script reference is stale: the root slot was released or reused",
            ));
        }
        slot.value.as_ref().cloned().ok_or_else(|| {
            self.stale_ref("script reference is stale: the rooted object was released")
        })
    }

    /// 运行时核对对象实现了指定 trait。
    ///
    /// `trait_name` 一般由 `#[rua::interface]` 生成的 `RuaInterface::SCRIPT_NAME`
    /// 提供；按全名优先、唯一末段名兜底在当前产物里查找 trait 符号。
    pub(crate) fn check_object_trait(
        &self,
        value: &Value,
        trait_name: &str,
    ) -> Result<(), RuaError> {
        if trait_name.is_empty() {
            return Ok(());
        }
        if !matches!(value, Value::Object(_)) {
            return Err(RuaError::new(
                ErrorKind::TypeMismatch,
                format!("a trait argument must be an object, found {:?}", value.kind()),
                Span::empty(),
            ));
        }
        let unit = self.unit.as_ref().ok_or_else(|| {
            RuaError::new(
                ErrorKind::HostError,
                "the host never handed the artifact to the VM (`vm.attach_unit`), so traits cannot be checked"
                    .to_string(),
                Span::empty(),
            )
        })?;
        let desc = self.object_descriptor(value).ok_or_else(|| {
            self.stale_ref("cannot check a stale or foreign script object")
        })?;
        let trait_sym = find_trait_symbol(unit, trait_name).ok_or_else(|| {
            RuaError::new(
                ErrorKind::TraitNotImplemented,
                format!("trait `{trait_name}` is not declared in the current unit"),
                Span::empty(),
            )
        })?;
        if !desc.implements(trait_sym) {
            return Err(RuaError::new(
                ErrorKind::TraitNotImplemented,
                format!(
                    "`{}` does not implement trait `{}`",
                    unit.symbol(desc.name),
                    trait_name
                ),
                Span::empty(),
            ));
        }
        Ok(())
    }

    /// 把值放进根表并生成内部凭证；调用方负责校验值类型并包成公开句柄。
    fn alloc_pin_token(&mut self, value: Value, unit: Arc<Unit>) -> bridge::ScriptRef {
        let idx = if let Some(i) = self.pinned_objects.iter().position(|s| s.value.is_none()) {
            let slot = &mut self.pinned_objects[i];
            slot.generation = slot.generation.wrapping_add(1);
            slot.value = Some(value);
            i
        } else {
            self.pinned_objects.push(PinSlot {
                generation: 1,
                value: Some(value),
            });
            self.pinned_objects.len() - 1
        };
        let generation = self.pinned_objects[idx].generation;
        bridge::ScriptRef {
            root: idx as u32,
            generation,
            vm_id: self.owner,
            unit_epoch: self.unit_epoch,
            unit,
        }
    }

    /// 把对象放进根表并生成内部凭证；调用方负责包成 [`bridge::ScriptObject`]。
    fn pin_token(&mut self, value: Value) -> Result<bridge::ScriptRef, RuaError> {
        self.drain_pending_releases();
        let unit = self.unit_arc().ok_or_else(|| {
            RuaError::new(
                ErrorKind::HostError,
                "the host never handed the artifact to the VM (`vm.attach_unit`), so objects cannot be pinned"
                    .to_string(),
                Span::empty(),
            )
        })?;
        if !matches!(value, Value::Object(_)) {
            return Err(RuaError::new(
                ErrorKind::TypeMismatch,
                format!("only script objects can be pinned, found {:?}", value.kind()),
                Span::empty(),
            ));
        }
        if self.object_descriptor(&value).is_none() {
            return Err(self.stale_ref("cannot pin a stale or foreign script object"));
        }
        Ok(self.alloc_pin_token(value, unit))
    }

    /// 把一个脚本对象放进 VM 的通用根表，返回不绑定接口的长期句柄。
    ///
    /// 只需要保活并按名调用时用这个；有接口类型时优先 [`Vm::pin_object_as`]，
    /// 在挂载阶段就核对 `impl Trait`。
    pub fn pin_object(
        &mut self,
        value: Value,
    ) -> Result<bridge::ScriptObject<bridge::Untyped>, RuaError> {
        let token = self.pin_token(value)?;
        Ok(bridge::ScriptObject::from_ref(
            token,
            Rc::clone(&self.pending_root_releases),
        ))
    }

    /// 把一个脚本对象放进 VM 的根表，并要求它实现 `T::SCRIPT_NAME` 对应的脚本 trait。
    ///
    /// 返回的 [`bridge::ScriptObject<T>`] 可长期保存；`Clone` 共享同一个根，
    /// 最后一个副本析构时自动释放。校验发生在挂载阶段，而不是等第一次回调
    /// 才发现 `any` 绕过了静态检查。
    pub fn pin_object_as<T: ?Sized + bridge::RuaInterface>(
        &mut self,
        value: Value,
    ) -> Result<bridge::ScriptObject<T>, RuaError> {
        self.check_object_trait(&value, T::SCRIPT_NAME)?;
        let token = self.pin_token(value)?;
        Ok(bridge::ScriptObject::from_ref(
            token,
            Rc::clone(&self.pending_root_releases),
        ))
    }

    /// 把一个脚本函数值或闭包放进 VM 根表，返回可长期保存的 [`bridge::ScriptCallable`]。
    ///
    /// 根表和 `ScriptObject` 共用：GC 会把闭包（及其捕获环境）当根扫描；`Clone` 共享根，
    /// 最后副本 `Drop` 后由 VM 在下一个安全点释放；`attach_unit` 热重载后旧句柄报
    /// `StaleObject`。
    pub fn pin_callable(
        &mut self,
        value: Value,
    ) -> Result<bridge::ScriptCallable, RuaError> {
        self.drain_pending_releases();
        let unit = self.unit_arc().ok_or_else(|| {
            RuaError::new(
                ErrorKind::HostError,
                "the host never handed the artifact to the VM (`vm.attach_unit`), so callables cannot be pinned"
                    .to_string(),
                Span::empty(),
            )
        })?;
        match &value {
            Value::Func(FuncRef(i)) => {
                if (*i as usize) >= unit.functions.len() {
                    return Err(self.stale_ref(format!(
                        "cannot pin function #{i}: it is outside the current unit"
                    )));
                }
            }
            Value::Closure(g) => {
                if self.closures.get(*g).is_none() {
                    return Err(self.stale_ref("cannot pin a stale or foreign closure"));
                }
            }
            other => {
                return Err(RuaError::new(
                    ErrorKind::TypeMismatch,
                    format!(
                        "only script functions or closures can be pinned as callables, found {:?}",
                        other.kind()
                    ),
                    Span::empty(),
                ));
            }
        }
        let token = self.alloc_pin_token(value, unit);
        Ok(bridge::ScriptCallable::from_ref(
            token,
            Rc::clone(&self.pending_root_releases),
        ))
    }

    /// 同 [`Vm::pin_callable`]，但额外校验脚本函数/闭包的**声明参数个数**。
    ///
    /// `#[rua::func]` 对带签名的 `ScriptCallable<(i64, f64), ()>` 生成这条路径：
    /// 脚本侧静态检查已经拦了普通写法，运行期这一层兜住 `any` 绕过检查的情况，
    /// 让签名不匹配在绑定阶段就返回 `TypeMismatch`，而不是拖到第一次事件派发。
    pub fn pin_callable_with_arity(
        &mut self,
        value: Value,
        expected: usize,
    ) -> Result<bridge::ScriptCallable, RuaError> {
        let unit = self.unit_arc().ok_or_else(|| {
            RuaError::new(
                ErrorKind::HostError,
                "the host never handed the artifact to the VM (`vm.attach_unit`), so callables cannot be pinned"
                    .to_string(),
                Span::empty(),
            )
        })?;
        let found = match &value {
            Value::Func(FuncRef(i)) => unit
                .functions
                .get(*i as usize)
                .map(|f| f.params as usize),
            Value::Closure(g) => self
                .closures
                .get(*g)
                .and_then(|cl| unit.functions.get(cl.func as usize))
                .map(|f| f.params as usize),
            _ => None,
        };
        if let Some(found) = found {
            if found != expected {
                return Err(RuaError::new(
                    ErrorKind::TypeMismatch,
                    format!(
                        "callable signature mismatch: expected a function with {expected} parameter(s), found {found}"
                    ),
                    Span::empty(),
                ));
            }
        }
        self.pin_callable(value)
    }

    /// 从长期 Callable 句柄重新进入脚本：每次调用显式借当前 `&mut Vm`。
    ///
    /// 失效句柄（跨 VM / 热重载 / 已释放）返回 `StaleObject`；参数个数或运行期错误
    /// 由脚本执行本身返回。调用的是普通函数值时不带捕获环境，闭包时铺回捕获环境。
    pub fn call_callable<A, R>(
        &mut self,
        callable: &bridge::ScriptCallable<A, R>,
        args: &[Value],
    ) -> Result<Value, RuaError> {
        self.drain_pending_releases();
        let value = self.resolve_script_ref(callable.token())?;
        let unit = Arc::clone(&callable.token().unit);
        match value {
            Value::Func(FuncRef(i)) => self.run_nested(&unit, i as usize, &[], args),
            Value::Closure(g) => {
                let (func, ups) = match self.closures.get(g) {
                    Some(cl) => (cl.func as usize, cl.ups.clone()),
                    None => return Err(self.stale_ref("the closure reference is stale")),
                };
                self.run_nested(&unit, func, &ups, args)
            }
            other => Err(RuaError::new(
                ErrorKind::TypeMismatch,
                format!(
                    "the pinned callable is not callable anymore, found {:?}",
                    other.kind()
                ),
                Span::empty(),
            )),
        }
    }

    /// 从长期句柄重新进入脚本：每次调用都显式借当前 `&mut Vm`。
    ///
    /// 先检查 VM id / 产物代际 / 槽位 generation；失效句柄统一返回
    /// [`ErrorKind::StaleObject`]，不会调到同槽的新对象。调用期间临时构造
    /// 一个 [`bridge::RuaObj`] 视图，方法派发仍走现有 `call_nested`。
    pub fn call_script<T: ?Sized>(
        &mut self,
        object: &bridge::ScriptObject<T>,
        method: &str,
        args: &[Value],
    ) -> Result<Value, RuaError> {
        self.drain_pending_releases();
        let value = self.resolve_script_ref(object.token())?;
        let view = bridge::RuaObj::new(self, value)?;
        view.call(method, args.to_vec())
    }

    /// 检查一个长期脚本对象句柄是否声明了带 `self` 的方法 `method`。
    ///
    /// 供宿主在 connect / subscribe 阶段做配置校验，把"方法名写错"提前到
    /// 订阅时返回失败，而不是等下一次事件派发才报错。
    pub fn script_object_has_method<T: ?Sized>(
        &self,
        object: &bridge::ScriptObject<T>,
        method: &str,
    ) -> bool {
        let Ok(value) = self.resolve_script_ref(object.token()) else {
            return false;
        };
        let Some(desc) = self.object_descriptor(&value) else {
            return false;
        };
        let unit = &object.token().unit;
        desc.methods
            .iter()
            .any(|m| m.has_self && unit.symbol(m.name) == method)
    }

    /// 当前根表里还活着的对象数；诊断与测试用。
    ///
    /// 析构后的释放请求在下一个 VM 安全点处理（例如 [`Vm::collect`]）。
    pub fn pinned_object_count(&self) -> usize {
        self.pinned_objects
            .iter()
            .filter(|s| s.value.is_some())
            .count()
    }

    /// 宿主回调脚本函数（绑定宏的 trait 桥）：在当前执行流之上跑一个函数。
    ///
    /// 和 [`Vm::run`] 的区别见 [`Vm::run_nested`] —— 不清栈、不清帧，所以外层
    /// 帧的局部变量仍在 GC 根集合里。这是"Rust 里回调脚本"唯一安全的入口。
    pub fn call_nested(
        &mut self,
        unit: &Unit,
        func: usize,
        args: Vec<Value>,
    ) -> Result<Value, RuaError> {
        self.run_nested(unit, func, &[], &args)
    }

    /// 值的对象描述符；不是对象给 `None`。绑定宏按它查方法表
    /// （`desc.methods`，和解释器的动态派发同一条路）。
    pub fn object_descriptor(&self, v: &Value) -> Option<&'static ClassDescriptor> {
        match v {
            Value::Object(r) => self.objects.get(*r).map(|o| o.desc),
            _ => None,
        }
    }

    /// 按名字找类型描述符。`type_name` 可写全名或末段。
    ///
    /// 返回 `&'static`：descriptor 是进程级的（`Box::leak` / arena），
    /// 不随 `unit` 的 `Arc` 一起走。
    fn find_type_desc(&self, type_name: &str) -> Result<&'static ClassDescriptor, RuaError> {
        let unit = self.unit.as_ref().ok_or_else(|| {
            RuaError::new(
                ErrorKind::HostError,
                "the host never handed the artifact to the VM (`vm.attach_unit`), so the host side cannot build script values".to_string(),
                Span::empty(),
            )
        })?;
        // 只取末段比较，且**不分配**：以前两边都 `to_string()`，一次装箱光
        // 类型名就要分配一串临时 String，字段越多越亏。
        let want = type_name.rsplit("::").next().unwrap_or(type_name);
        unit.types
            .iter()
            .find(|d| unit.symbol(d.name).rsplit("::").next().unwrap_or("") == want)
            .copied()
            .ok_or_else(|| {
                // 同理：宿主拼错类型名时，把现有的列出来。没有 `.ruai` 这一层，
                // 这是开发者唯一能直接看到"有哪些类型可用"的地方。
                let known: Vec<&str> = unit
                    .types
                    .iter()
                    .map(|d| unit.symbol(d.name).rsplit("::").next().unwrap_or(""))
                    .collect();
                RuaError::new(
                    ErrorKind::TypeMismatch,
                    format!(
                        "there is no type `{type_name}` in the script (known: {})",
                        known.join(", ")
                    ),
                    Span::empty(),
                )
            })
    }

    /// 按名字造一个 enum 值（宿主侧 `Ok(v)` / `Err("...")`）。
    ///
    /// 编译期构造变体时 tag 是常量（`emit` 的 `variant_tuple` 直接写
    /// `InitField($tag, k)`），运行期**看不到**它 —— 所以 v3 起 descriptor 带
    /// 变体表，这里按名字查 tag。
    ///
    /// 载荷落进 `$0`：元组变体的第一个位置。单元变体传 `None`。
    pub fn make_enum(
        &mut self,
        type_name: &str,
        variant: &str,
        payload: Option<Value>,
    ) -> Result<Value, RuaError> {
        match payload {
            None => self.make_enum_fields(type_name, variant, &[]),
            // 单载荷落到 `$0`：元组变体只有一个字段时就是它
            Some(p) => self.make_enum_fields(type_name, variant, &[("$0", p)]),
        }
    }

    /// 带完整载荷的版本：`payload` 按 `VariantShape::field_name` 给的字段名
    /// （元组变体 `$0` / `$1`，具名变体是源码里的字段名）。
    ///
    /// `make_enum` 只够单载荷用；`#[rua::ty]` 导出多字段变体走这条。
    pub fn make_enum_fields(
        &mut self,
        type_name: &str,
        variant: &str,
        payload: &[(&str, Value)],
    ) -> Result<Value, RuaError> {
        let desc = self.find_type_desc(type_name)?;
        let unit = self.unit.clone().expect("`find_type_desc` already confirmed it");
        let tag = desc
            .variant_tag(variant, |s| unit.symbol(s))
            .ok_or_else(|| {
                RuaError::new(
                    ErrorKind::TypeMismatch,
                    format!("`{}` has no variant `{variant}`", unit.symbol(desc.name)),
                    Span::empty(),
                )
            })?;

        let mut slots = vec![Value::None; desc.fields.len()];
        let tag_idx = desc
            .fields
            .iter()
            .position(|f| unit.symbol(f.name) == "$tag")
            .ok_or_else(|| {
                RuaError::new(
                    ErrorKind::HostError,
                    format!("`{}` has no `$tag` slot (descriptor and emit disagree)", unit.symbol(desc.name)),
                    Span::empty(),
                )
            })?;
        slots[tag_idx] = Value::Int(i64::from(tag));
        for (fname, v) in payload {
            let idx = desc
                .fields
                .iter()
                .position(|f| unit.symbol(f.name) == *fname)
                .ok_or_else(|| {
                    RuaError::new(
                        ErrorKind::HostError,
                        format!(
                            "variant `{variant}` of `{}` has no payload field `{fname}`",
                            unit.symbol(desc.name)
                        ),
                        Span::empty(),
                    )
                })?;
            slots[idx] = v.clone();
        }
        let name = unit.symbol(desc.name);
        let r = self.alloc_object(Object { desc, name, fields: slots.into() });
        Ok(Value::Object(r))
    }

    /// 按字段名造一个脚本 `struct` 值（`#[rua::ty]` 的 `to_value` 走这里）。
    ///
    /// 没给的字段留 `None`。字段名对不上就是宿主侧写错了 —— 报错而不是留空。
    pub fn make_struct(
        &mut self,
        type_name: &str,
        fields: &[(&str, Value)],
    ) -> Result<Value, RuaError> {
        let desc = self.find_type_desc(type_name)?;
        let label = self
            .unit
            .as_ref()
            .map(|u| u.symbol(desc.name))
            .unwrap_or("<unknown type>");
        // 报错时把**现有字段列出来**：没有接口文件之后，`P` 有哪些字段
        // 只活在宿主那份 `#[rua::ty]` 里，脚本侧写错名字时不给清单就等于
        // 让人回去翻 Rust 源码。
        let available: String = {
            let unit = self.unit.as_ref();
            desc.fields
                .iter()
                .map(|f| unit.map(|u| u.symbol(f.name)).unwrap_or("?"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let no_field = |fname: &str| {
            RuaError::new(
                ErrorKind::TypeMismatch,
                format!("`{label}` has no field `{fname}` (available: {available})"),
                Span::empty(),
            )
        };
        let mut slots = vec![Value::None; desc.fields.len()];
        for (fname, v) in fields {
            // 先哈希一次把字段名换成 `SymbolId`，剩下全是 u32 比较。
            // 字符串版是 O(N²)：8 个字段一次装箱要三十来次 `str::eq`。
            let id = *self.sym_index.get(*fname).ok_or_else(|| no_field(fname))?;
            let idx = desc
                .fields
                .iter()
                .position(|f| f.name == id)
                .ok_or_else(|| no_field(fname))?;
            slots[idx] = v.clone();
        }
        let r = self.alloc_object(Object {
            desc,
            name: label,
            fields: slots.into(),
        });
        Ok(Value::Object(r))
    }

    /// 读对象的一个字段（`#[rua::ty]` 的 `from_value` 走这里）。
    ///
    /// 不是对象、没有这个字段都给 `None` —— 调用方负责报"类型不对"。
    pub fn get_field(&self, v: &Value, field: &str) -> Option<Value> {
        let Value::Object(r) = v else {
            return None;
        };
        let obj = self.objects.get(*r)?;
        let unit = self.unit.as_ref()?;
        // 直接比字符串，不走 `sym_index`：这条路每个字段本来只花一次
        // `str::eq`（先比长度，再比字节），换成人名哈希反而更贵 —— 实测
        // 2 字段的拆包从 54 ns 涨到 125 ns。
        let idx = obj
            .desc
            .fields
            .iter()
            .position(|f| unit.symbol(f.name) == field)?;
        obj.fields.get(idx).cloned()
    }

    /// `print` / `to_string` 用的渲染：对象带 `fmt` 就调它，否则退回结构渲染。
    ///
    /// 静态类型已知时 emit 已经把 `Display` 编成显式调用；这里补的是**动态**那一半
    /// —— `let o: any = p; print(o)` 以前打 `<P#0>`，一次指针对不上就把"实现了
    /// `Display`"这件事说成没有。
    fn display_fmt(&mut self, unit: &Unit, v: &Value) -> String {
        self.display_fmt_inner(unit, v, false)
    }

    /// 一层 `fmt` 入口：深度在这里计，所以容器逐元素递归也受同一道护栏管。
    /// `fmt` 里 `print(self)`、自引用容器都会绕回来 —— 撞到上限就退回结构渲染，
    /// 打印最多不好看，不能把进程打崩。
    fn display_fmt_inner(&mut self, unit: &Unit, v: &Value, quoted: bool) -> String {
        if self.fmt_depth >= FMT_MAX_DEPTH {
            return self.render(v, quoted);
        }
        self.fmt_depth += 1;
        let out = self.display_fmt_body(unit, v, quoted);
        self.fmt_depth -= 1;
        out
    }

    /// `display_fmt_inner` 的本体。`quoted` 只在容器内部为真（和 `render` 同口径：
    /// `["a"]` 里的字符串带引号，`print("a")` 不带）。
    fn display_fmt_body(&mut self, unit: &Unit, v: &Value, quoted: bool) -> String {
        match v {
            // 容器逐元素走同一条路：`print([p])` 不该因为 p 被装进数组就退回 `<P#0>`
            Value::Array(r) => {
                let Some(items) = self.arrays.get(*r).cloned() else {
                    return "<array?>".into();
                };
                let inner: Vec<String> = items
                    .iter()
                    .map(|i| self.display_fmt_inner(unit, i, true))
                    .collect();
                format!("[{}]", inner.join(", "))
            }
            Value::Dict(r) => {
                let Some(d) = self.dicts.get(*r) else {
                    return "<dict?>".into();
                };
                let pairs: Vec<(Value, Value)> =
                    d.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
                let inner: Vec<String> = pairs
                    .iter()
                    .map(|(k, v)| {
                        format!(
                            "{}: {}",
                            self.display_fmt_inner(unit, k, true),
                            self.display_fmt_inner(unit, v, true)
                        )
                    })
                    .collect();
                format!("{{{}}}", inner.join(", "))
            }
            Value::Object(r) => {
                // 借用要在这里结束，`run_nested` 需要 `&mut self`
                let idx = self
                    .objects
                    .get(*r)
                    .and_then(|o| {
                        o.desc
                            .methods
                            .iter()
                            .find(|m| m.has_self && unit.symbol(m.name) == "fmt")
                    })
                    .map(|m| m.func.0 as usize);
                match idx {
                    Some(idx)
                        if let Ok(Value::Str(s)) =
                            self.run_nested(unit, idx, &[], std::slice::from_ref(v)) =>
                    {
                        match self.strings.get(s) {
                            Some(text) => text.to_string(),
                            None => "<object?>".into(),
                        }
                    }
                    _ => self.render(v, quoted),
                }
            }
            _ => self.render(v, quoted),
        }
    }

    // ------------------------------------------------------------ 主循环

    fn execute(&mut self, unit: &Unit, start_ip: usize) -> Result<Stop, RuaError> {
        // 从**最后一帧**起跑：顶层时它就是唯一一帧；`run_nested` 在已有帧之上
        // 压一帧再进来，那时必须从新帧开始，不能回头重跑外层的入口函数。
        let mut func: Arc<Function> =
            Arc::clone(&unit.functions[self.frames[self.frames.len() - 1].func]);
        let mut ip: usize = start_ip;

        #[cfg(feature = "jit-hooks")]
        self.ensure_profiles(unit);

        loop {
            // GC 安全点：只在两条指令之间扫。分配点是"对象进了 arena、还没
            // 写回栈槽"的半成品状态，在那里扫会把刚分配的对象当成垃圾。
            if self.gc_pending {
                self.collect();
            }
            let frame_base = self.frames.last().expect("at least one frame").base as usize;
            let instr = match func.code.get(ip) {
                Some(i) => *i,
                // 走到末尾没有 return：当作返回 None（编译器总会补 Return，这里是保险）
                None => {
                    if let Some(v) = self.unwind(unit, Value::None, &mut func, &mut ip)? {
                        return Ok(Stop::Return(v));
                    }
                    continue;
                }
            };
            self.steps += 1;
            ip += 1;

            // 类型反馈：只写旁表，不参与任何判断（ADR-004 §10.1）。
            // feature 关掉时整段不编进来，连一次条件判断都不留。
            #[cfg(feature = "jit-hooks")]
            if self.op_stats_on {
                self.op_counts[instr.op as usize] += 1;
            }
            #[cfg(feature = "jit-hooks")]
            if instr.op.profiles() {
                let fi = self.frames[self.frames.len() - 1].func;
                self.observe(fi, ip - 1, instr, frame_base);
            }

            let a = instr.a as usize;
            let b = instr.b as usize;
            let c = instr.c as usize;
            let aux = instr.aux;

            macro_rules! r {
                ($i:expr) => {
                    frame_base + $i
                };
            }

            match instr.op {
                Op::Nop | Op::GcCheck => {}

                // 主动中止：把 `stack[a]` 里的字符串当错误消息抛出去。
                //
                // 目前唯一的产生者是 `as`（ADR-012）—— 类型断言失败。
                // 它不走 `Result`，因为"这个值不是这个类型"是**程序写错了**，
                // 不是可恢复的运行时状况，和除零同类。
                //
                // 取消息这一步抽成 `#[inline(never)]`：主循环的代码体积是性能项，
                // 而这条指令在正常路径上一次都不执行。
                Op::Panic => return Err(self.op_panic(r!(a), &func, ip)),

                Op::LoadConst => {
                    let v = self.const_value(&func, aux)?;
                    self.stack[r!(a)] = v;
                }
                Op::LoadNone => self.stack[r!(a)] = Value::None,
                Op::LoadBool => self.stack[r!(a)] = Value::Bool(b != 0),
                Op::Move => self.stack[r!(a)] = self.stack[r!(b)].clone(),

                // 建闭包（ADR-082）：`a = dst, b = 捕获值窗口起点, c = 个数,
                // aux = 常量池下标（那个 `Const::Func` 已由编译期回填成真下标）`。
                //
                // 捕获值**按值拷一份**进闭包的环境。窗口可以就是 dst：先读
                // `base..base+n` 再写 `dst`，`base` 那格之后没人再读。
                //
                // 没有捕获时不建堆对象，直接给一个 `Func` —— 这是绝大多数
                // 匿名函数（`arr.map(|x| x + 1)`），别为一层环境白分配一次。
                Op::Closure => {
                    let Const::Func(fi) = func.consts.at(aux) else {
                        return Err(self.err(
                            &func,
                            ip,
                            ErrorKind::HostError,
                            "the `Closure` constant is not a function index",
                        ));
                    };
                    if c == 0 {
                        self.stack[r!(a)] = Value::Func(FuncRef(fi));
                    } else {
                        let ups: Vec<Value> =
                            self.stack[r!(b)..r!(b) + c].iter().cloned().collect();
                        let g = self.alloc_closure(Closure { func: fi, ups });
                        self.stack[r!(a)] = Value::Closure(g);
                    }
                }

                Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Rem => {
                    let lhs = self.stack[r!(b)].clone();
                    let rhs = self.stack[r!(c)].clone();
                    let v = self.arith(instr.op, &lhs, &rhs, &func, ip)?;
                    self.stack[r!(a)] = v;
                }
                // 位运算走 `bitwise`（ADR-042）：和算术共用指令形状，但
                // 形状一样不代表该挤进同一个函数 —— 算术那支每次 `+` 都进。
                Op::BitAnd | Op::BitOr | Op::BitXor | Op::Shl | Op::Shr => {
                    let lhs = self.stack[r!(b)].clone();
                    let rhs = self.stack[r!(c)].clone();
                    let v = self.bitwise(instr.op, &lhs, &rhs, &func, ip)?;
                    self.stack[r!(a)] = v;
                }
                Op::Neg => {
                    let v = match &self.stack[r!(b)] {
                        // `-i64::MIN` 没有对应的正数：checked 后报溢出，不回绕成
                        // 自己（那会让 `-x == x` 静默成立）。
                        Value::Int(i) => match i.checked_neg() {
                            Some(n) => Value::Int(n),
                            None => {
                                return Err(self.err(
                                    &func,
                                    ip,
                                    ErrorKind::Overflow,
                                    format!("`-({i})` is outside the 64-bit integer range"),
                                ));
                            }
                        },
                        Value::Float(f) => Value::Float(-f),
                        _ => {
                            return Err(self.err(
                                &func,
                                ip,
                                ErrorKind::TypeMismatch,
                                "unary `-` needs a number",
                            ));
                        }
                    };
                    self.stack[r!(a)] = v;
                }
                Op::Not => {
                    let v = match &self.stack[r!(b)] {
                        Value::Bool(x) => Value::Bool(!x),
                        _ => {
                            return Err(self.err(
                                &func,
                                ip,
                                ErrorKind::TypeMismatch,
                                "`!` needs a bool",
                            ));
                        }
                    };
                    self.stack[r!(a)] = v;
                }

                Op::Eq | Op::Ne | Op::Lt | Op::Le | Op::Gt | Op::Ge => {
                    let lhs = self.stack[r!(b)].clone();
                    let rhs = self.stack[r!(c)].clone();
                    let v = self.compare(instr.op, &lhs, &rhs, &func, ip)?;
                    self.stack[r!(a)] = Value::Bool(v);
                }

                Op::ToInt => {
                    self.stack[r!(a)] = self.to_int(r!(b), &func, ip)?;
                }
                Op::ToFloat => {
                    self.stack[r!(a)] = self.to_float(r!(b), &func, ip)?;
                }

                Op::ToString => self.op_to_string(unit, r!(a), r!(b)),
                // `await`（ADR-067 B3）：已完成的 Future 直接取值。
                // 未完成**报错不阻塞** —— 阻塞会把单线程 executor 自己卡死；
                // 挂起要等 C 阶段的就绪队列，在那之前 `thread::join` 才是等的办法。
                Op::Await => {
                    let v = self.stack[r!(b)].clone();
                    match self.probe_await(&v)? {
                        AwaitOut::Ready(val) => self.stack[r!(a)] = val,
                        // 挂起：**从主循环里正常退出去**，把现场交给驱动。
                        // `ip` 已经越过 `Await`，所以退一格 —— 醒来重跑这一条，
                        // 那时值已经好了，把结果写进 `a` 再往下走。
                        AwaitOut::Blocked(h) => {
                            if self.current_coro.is_none() {
                                return Err(self.err(
                                    &func,
                                    ip,
                                    ErrorKind::HostError,
                                    "cannot suspend here: there is no coroutine outside to suspend",
                                ));
                            }
                            self.resume_ip = ip - 1;
                            self.suspend = Some(h);
                            self.suspends += 1;
                            return Ok(Stop::Suspend);
                        }
                    }
                }
                // `async fn` 的返回出口（ADR-067）：值包成**已完成**的 Future。
                // 惰性求值要等 B3 后半的协程帧，这里先把链路打通。
                // `async fn` 的调用（ADR-067）：**只建协程，不执行函数体**。
                // 还差协程对象与驱动入口，先明确报错而不是悄悄当同步调用跑。
                Op::CallAsync => {
                    // **只建协程，不执行函数体**（ADR-067）。
                    // 实参按调用窗口的约定排在 dst+1 起的连续槽里。
                    // 帧不在这里装：第一次被 `await` 驱动时才建，装帧逻辑只写一份。
                    let dst = r!(a);
                    // `b` 是**实参个数**，不是槽号：别加 `frame_base`（和 `Op::Call` 一致）。
                    let argc = b;
                    let args: Vec<Value> =
                        (0..argc).map(|i| self.stack[dst + 1 + i].clone()).collect();
                    let idx = self.coros.len();
                    self.coros.push(Coroutine::new(aux as usize, args));
                    let h = self.new_coro(idx);
                    self.stack[dst] = h;
                    // **在协程里创建协程 = 提交一个任务**（ADR-067 §13）：直接排进
                    // 就绪队列。没有这一条，两个协程永远不可能交替推进 —— 只能
                    // 父协程 `await` 一个、跑完、再 `await` 下一个，那就退回成
                    // "加了断点的同步调用"了。
                    //
                    // 同步上下文里不排：那时没有调度器在转，`let h = f()` 保持
                    // "只建对象、一行都不跑"的惰性（`async_fn_is_lazy` 守的就是这条）。
                    if self.current_coro.is_some() {
                        self.enqueue(idx);
                    }
                }
                Op::MakeFuture => {
                    let v = self.stack[r!(b)].clone();
                    let w = self.to_wire(&v)?;
                    let h = self.new_job(JobState::Done(w));
                    self.stack[r!(a)] = h;
                }

                Op::IsType => {
                    self.op_is_type(r!(a), r!(b), aux);
                }
                Op::CheckNotNone => self.op_check_not_none(r!(a), &func, ip)?,
                Op::CheckType => {
                    self.op_check_type(r!(a), aux, unit, &func, ip)?;
                }

                Op::Jump => {
                    ip = (ip as i64 + instr.rel() as i64) as usize;
                }
                Op::JumpIf | Op::JumpIfNot => {
                    let v = &self.stack[r!(a)];
                    let take = match v {
                        Value::Bool(x) => *x,
                        _ => {
                            return Err(self.err(
                                &func,
                                ip,
                                ErrorKind::TypeMismatch,
                                "a branch condition must be bool (Rua has no truthiness)",
                            ));
                        }
                    };
                    if take == (instr.op == Op::JumpIf) {
                        ip = (ip as i64 + instr.rel() as i64) as usize;
                    }
                }

                Op::Return => {
                    let v = self.stack[r!(a)].clone();
                    if let Some(out) = self.unwind(unit, v, &mut func, &mut ip)? {
                        return Ok(Stop::Return(out));
                    }
                }
                Op::ReturnNone => {
                    if let Some(out) = self.unwind(unit, Value::None, &mut func, &mut ip)? {
                        return Ok(Stop::Return(out));
                    }
                }

                // `?`（ADR-007 §5）：Result 失败上抛、None 上抛、普通值透传。
                //
                // 逻辑抽到 `#[inline(never)]` 的函数里：它几乎不在热路径上，
                // 留在主循环里会把解释器的代码撑大、挤掉分派热点。
                Op::TryPropagate => {
                    if let Some(out) = self.try_propagate(unit, r!(a), r!(b), &mut func, &mut ip)? {
                        return Ok(Stop::Return(out));
                    }
                }

                Op::Call => {
                    let (is_builtin, idx) = decode_callee(aux);
                    let argc = b;
                    if is_host(aux) {
                        let v = self.call_host(
                            unit,
                            host_index(aux),
                            frame_base + a + 1,
                            argc,
                            &func,
                            ip,
                        )?;
                        self.stack[r!(a)] = v;
                        continue;
                    }
                    if is_builtin {
                        let Some(bi) = Builtin::from_index(idx) else {
                            return Err(self.err(
                                &func,
                                ip,
                                ErrorKind::HostError,
                                "unknown builtin index",
                            ));
                        };
                        let v = self.call_builtin(unit, bi, frame_base + a + 1, argc, &func, ip)?;
                        self.stack[r!(a)] = v;
                        continue;
                    }

                    let Some(callee) = unit.functions.get(idx as usize) else {
                        return Err(self.err(&func, ip, ErrorKind::Arity, "the call target is not in the function table"));
                    };

                    // 编过的函数：native 直调。帧仍然由 Rust 这边压 —— 这里
                    // 只把"算"这一半交给机器码，栈与帧的所有权不动（ADR-046）。
                    //
                    // 只查一次表：`jit_lookup` 拿到入口就直接调，不再让
                    // `jit_invoke` 回头查第二遍（调用密集的基准对这张表的
                    // 每一次多余查找都敏感）。
                    #[cfg(any(feature = "jit", feature = "aot"))]
                    if let Some(native) = self.jit_lookup(idx as usize) {
                        match self.jit_call(unit, native, idx as usize, frame_base + a + 1, argc) {
                            Some(v) => {
                                self.stack[frame_base + a] = v;
                                continue;
                            }
                            None => {
                                return Err(self.jit_err.take().unwrap_or_else(|| {
                                    RuaError::new(
                                        ErrorKind::HostError,
                                        "JIT threw but produced no error",
                                        Span::empty(),
                                    )
                                }));
                            }
                        }
                    }

                    // 被调帧的 r0 = 调用者的窗口起点（调用约定第 1 步）
                    let new_base = (frame_base + a + 1) as u32;
                    self.ensure(new_base as usize + callee.frame_slots as usize);
                    for slot in (new_base as usize + argc)
                        ..(new_base as usize + callee.frame_slots as usize)
                    {
                        self.stack[slot] = Value::None;
                    }
                    self.frames.push(Frame {
                        func: idx as usize,
                        base: new_base,
                        ret_ip: ip as u32,
                        ret_slot: (frame_base + a) as u32,
                    });
                    func = Arc::clone(callee);
                    ip = 0;

                    // 热度计数：到阈值就把这个函数编出来（下一次调用直调）。
                    #[cfg(feature = "jit")]
                    if let Some(j) = self.jit.as_mut() {
                        j.note_call(unit, idx as usize);
                    }
                }

                Op::CallDyn => {
                    // 返回值 `false` = 这次没压帧（外部函数指针），结果已经在
                    // `stack[a]` 里了，主循环直接往下走。
                    self.op_call_dyn(unit, r!(a), b, r!(c), &mut func, &mut ip)?;
                }

                Op::CallMethodDyn => {
                    // 接收者在 `a+1`（就是 arg0），按它的 descriptor 找方法名。
                    // 找不到就是"这个类型没有这个方法"，不是"类型推错了" —— 后者
                    // 编译期就该拦住，到这里说明是动态值。
                    let argc = b;
                    let name = SymbolId(aux);
                    // 内建接收者（array / dict / string / int / float）就地算完，
                    // 只有对象才真的要开帧。
                    if let Some(v) =
                        self.method_fast(unit, frame_base, r!(a), argc, name, &func, ip)
                    {
                        self.stack[r!(a)] = v?;
                        continue;
                    }
                    // 句柄没有 descriptor。`resolve_method` 为这种情况造的是一条
                    // "`x` 不能在 host 上调用：动态分派只认 struct 实例" 的错误消息
                    // —— 每次成功的方法调用都要先白造两条 String（`format!` +
                    // `to_lowercase`），实测占了句柄方法调用的一半开销。
                    //
                    // 句柄的分派路径只有 `method_host_on_object` 一条，直接走它。
                    if matches!(self.stack[r!(a) + 1], Value::Host(_))
                        && let Some(v) = self.method_host_on_object(
                            frame_base,
                            r!(a),
                            argc,
                            name,
                            unit,
                            &func,
                            ip,
                        )
                    {
                        self.stack[r!(a)] = v?;
                        continue;
                    }
                    // 脚本自己的 `impl` 优先；没有再看宿主挂在类型上的方法
                    // （`#[rua::impls]` 生的 `register_type_method`）。
                    let idx = match self.resolve_method(unit, r!(a), argc, name, &func, ip) {
                        Ok(idx) => idx,
                        Err(e) => match self.method_host_on_object(
                            frame_base,
                            r!(a),
                            argc,
                            name,
                            unit,
                            &func,
                            ip,
                        ) {
                            Some(v) => {
                                self.stack[r!(a)] = v?;
                                continue;
                            }
                            None => return Err(e),
                        },
                    };
                    let callee = Arc::clone(&unit.functions[idx]);
                    let new_base = (frame_base + a + 1) as u32;
                    self.ensure(new_base as usize + callee.frame_slots as usize);
                    for slot in (new_base as usize + argc)
                        ..(new_base as usize + callee.frame_slots as usize)
                    {
                        self.stack[slot] = Value::None;
                    }
                    self.frames.push(Frame {
                        func: idx,
                        base: new_base,
                        ret_ip: ip as u32,
                        ret_slot: (frame_base + a) as u32,
                    });
                    func = callee;
                    ip = 0;
                }

                // 容器 / 对象：逻辑都在 `Vm::op_*` 里，解释器与 JIT/AOT 的 helper
                // 共用同一份（ADR-046 的"语义不分叉"）。
                Op::NewArray => self.op_new_array(r!(a), b),
                Op::ArrayPush => self.op_array_push(r!(a), r!(b), &func, ip)?,
                Op::ArrayLen => self.op_array_len(r!(a), r!(b), &func, ip)?,
                Op::ArrayGet => self.op_array_get(r!(a), r!(b), r!(c), &func, ip)?,
                Op::ArraySet => self.op_array_set(r!(a), r!(b), r!(c), &func, ip)?,
                Op::NewDict => self.op_new_dict(r!(a), b),
                Op::DictLen => self.op_dict_len(r!(a), r!(b), &func, ip)?,
                Op::DictGet => self.op_dict_get(r!(a), r!(b), r!(c), &func, ip)?,
                Op::DictSet => self.op_dict_set(r!(a), r!(b), r!(c), &func, ip)?,
                Op::DictEntry => self.op_dict_entry(r!(a), r!(b), r!(c), aux, &func, ip)?,
                Op::ConcatN => self.op_concat_n(unit, r!(a), r!(b), c as usize),
                Op::NewObject => self.op_new_object(unit, r!(a), aux, &func, ip)?,
                Op::NewColumn => self.op_new_column(unit, r!(a), aux, &func, ip)?,
                Op::InitField => self.op_init_field(unit, r!(a), r!(b), aux, &func, ip)?,
                Op::GetFieldDyn => self.op_get_field(unit, r!(a), r!(b), aux, &func, ip)?,
                Op::LoadField => {
                    self.op_load_field(unit, r!(a), r!(b), c as usize, aux, &func, ip)?;
                }
                Op::SetFieldDyn => self.op_set_field(unit, r!(a), r!(b), aux, &func, ip)?,
                Op::StoreField => {
                    self.op_store_field(unit, r!(a), r!(b), c as usize, aux, &func, ip)?;
                }

                other => {
                    return Err(self.err(
                        &func,
                        ip,
                        ErrorKind::HostError,
                        format!("instruction `{}` is not implemented in the VM yet", other.mnemonic()),
                    ));
                }
            }
        }
    }

    /// 弹帧。栈空即整个调用结束（返回 `Some`），否则继续跑调用者（返回 `None`）。
    // ------------------------------------------------ 类型反馈（jit-hooks）

    /// 旁表按"函数 → ip"分配，第一条指令执行前就绪。
    #[cfg(feature = "jit-hooks")]
    fn ensure_profiles(&mut self, unit: &Unit) {
        if self.profiles.len() != unit.functions.len() {
            self.profiles = unit
                .functions
                .iter()
                .map(|f| vec![ProfileSlot::default(); f.code.len()])
                .collect();
        }
    }

    /// 执行前记一笔（语义见 ADR-005 §6）。
    ///
    /// 只读栈上的操作数，不改变任何执行状态；`#[inline(never)]` 是为了在
    /// feature 打开时也别把主循环撑大（上一轮实测过布局对热循环的影响）。
    #[cfg(feature = "jit-hooks")]
    #[inline(never)]
    fn observe(
        &mut self,
        func_idx: usize,
        ip: usize,
        instr: rua_bytecode::Instr,
        frame_base: usize,
    ) {
        enum Obs {
            /// 算术/比较：左右操作数的 kind。
            Pair(Kind, Kind),
            /// 唯一目标：函数下标 / 字段槽号 / 元素 kind / 被调值的 kind。
            Id(u32),
            None,
        }

        let a = frame_base + instr.a as usize;
        let b = frame_base + instr.b as usize;
        let c = frame_base + instr.c as usize;

        let obs = match instr.op {
            Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Rem => {
                Obs::Pair(self.stack[b].kind(), self.stack[c].kind())
            }
            Op::BitAnd | Op::BitOr | Op::BitXor | Op::Shl | Op::Shr => {
                Obs::Pair(self.stack[b].kind(), self.stack[c].kind())
            }
            Op::Eq | Op::Ne | Op::Lt | Op::Le | Op::Gt | Op::Ge => {
                Obs::Pair(self.stack[b].kind(), self.stack[c].kind())
            }
            // 直接调用：目标在指令里，记它只为拿到"这个点被调了多少次"。
            Op::Call => Obs::Id(instr.aux),
            // 字段：记命中的**槽号**（不是符号 id）——JIT 要的是固定偏移。
            Op::GetFieldDyn | Op::SetFieldDyn => {
                let owner = if instr.op == Op::GetFieldDyn { b } else { a };
                let sym = SymbolId(instr.aux);
                match self.stack[owner] {
                    Value::Object(r) => self
                        .objects
                        .get(r)
                        .and_then(|o| o.desc.fields.iter().position(|f| f.name == sym))
                        .map_or(Obs::None, |i| Obs::Id(i as u32)),
                    _ => Obs::None,
                }
            }
            // 容器：记元素 kind（空容器没有元素，留空）。
            Op::ArrayGet => match self.stack[b] {
                Value::Array(r) => self
                    .arrays
                    .get(r)
                    .and_then(|items| items.first())
                    .map_or(Obs::None, |v| Obs::Id(v.kind() as u32)),
                _ => Obs::None,
            },
            Op::DictGet => match self.stack[b] {
                Value::Dict(r) => self
                    .dicts
                    .get(r)
                    .and_then(|d| d.values().next())
                    .map_or(Obs::None, |v| Obs::Id(v.kind() as u32)),
                _ => Obs::None,
            },
            _ => Obs::None,
        };

        match obs {
            Obs::Pair(x, y) => self.profiles[func_idx][ip].note_pair(x, y),
            Obs::Id(v) => self.profiles[func_idx][ip].note_id(v),
            Obs::None => {}
        }
    }

    /// 读反馈旁表（`Vm` 上一次执行留下的）。JIT / 报表用。
    #[cfg(feature = "jit-hooks")]
    pub fn profiles(&self) -> &[Vec<ProfileSlot>] {
        &self.profiles
    }

    /// 打开 / 关掉操作码直方图。关着的时候主循环里只多一次可预测分支。
    #[cfg(feature = "jit-hooks")]
    pub fn set_op_stats(&mut self, on: bool) {
        self.op_stats_on = on;
    }

    /// 各操作码**执行过**的次数，按 `op as usize` 索引（`OP_COUNT` 格）。
    ///
    /// 只统计启动直方图之后跑过的那些：`set_op_stats(true)` 之前是 0。
    #[cfg(feature = "jit-hooks")]
    pub fn op_stats(&self) -> &[u64; OP_COUNT] {
        &self.op_counts
    }

    /// 打开 / 关闭 baseline JIT（ADR-046）。
    ///
    /// 默认**关**。两个理由：一次性脚本编一次纯亏；而且这是全仓库唯一会引外部
    /// 依赖的 feature，默认构建必须保持零依赖（wasm 与跨平台的前提）。
    ///
    /// 开与不开，**语义必须完全一致** —— 不一样的只有快慢，以及"哪些函数被编"。
    #[cfg(feature = "jit")]
    pub fn set_jit(&mut self, on: bool) {
        match (on, self.jit.is_some()) {
            (true, false) => self.jit = jit::Jit::new(true),
            (false, true) => self.jit = None,
            _ => {}
        }
    }

    /// (已编函数数, 判过"不能编"的函数数)。没开 JIT 是 `None`。
    #[cfg(feature = "jit")]
    pub fn jit_stats(&self) -> Option<(usize, usize)> {
        self.jit.as_ref().map(|j| j.stats())
    }

    fn unwind(
        &mut self,
        unit: &Unit,
        value: Value,
        func: &mut Arc<Function>,
        ip: &mut usize,
    ) -> Result<Option<Value>, RuaError> {
        let frame = self.frames.pop().expect("at least one frame");
        if self.frames.is_empty() || self.frames.len() == self.nest_floor {
            return Ok(Some(value));
        }
        self.stack[frame.ret_slot as usize] = value;
        let caller = &self.frames[self.frames.len() - 1];
        *func = Arc::clone(&unit.functions[caller.func]);
        *ip = frame.ret_ip as usize;
        Ok(None)
    }

    /// `CallDyn`：被调值是槽 `c` 里的值，实参从 `a+1` 起连续摆放。
    ///
    /// 注意 `a` / `c` 传进来时**已经是绝对槽号**（主循环里的 `r!(..)` 加过
    /// `frame_base`），这里不要再加一次。
    ///
    /// 两种可调用物（ADR-008）：
    /// 1. `Value::Func` —— 普通函数值 / 无捕获匿名函数；
    /// 2. 带 `call` 方法的对象 —— "struct 存状态 + call 当函数"，
    ///    这是捕获闭包的等价物，且不需要任何闭包机制。
    ///
    /// `inline(never)`：主循环的代码体积是性能项，动态调用本来就走得不频繁，
    /// 没必要为了省一次调用把它塞回分派循环里。
    /// `IsType a, b, type_id`：`stack[b]` 是不是那个类型。**只回答是/不是，不抛错** ——
    /// `match` 的 struct 解构靠它判断"不命中"，而 `CheckType` 是会抛错的。
    /// 槽号传进来时已经是绝对的（主循环已加过 `frame_base`）。
    /// `Panic` 的消息：`stack[slot]` 是字符串就用它，否则给个兜底文案。
    /// 抽出来是为了不让这段（含一次 arena 查找）长在主循环里。
    #[inline(never)]
    fn panic_message(&self, slot: usize) -> String {
        match self.stack[slot] {
            Value::Str(s) => self.strings.get(s).cloned().unwrap_or_default(),
            _ => "assertion failed".to_string(),
        }
    }

    /// "这个值当下是不是 `type_id` 这个类型"（ADR-073）。
    ///
    /// `as`（`Op::CheckType`，失败要报错）与 `match`（`Op::IsType`，只回答
    /// 是/不是）都走这一处。以前两边各写一遍特例，加一个静态号要改两处，
    /// 漏一处就是两个断言对同一个值给出不同答案 —— 那条"`CFunc` 也算
    /// `function`"的特例就是这么来的，它让 `f as function` 为真，与
    /// `compatible` 的"extern 与普通函数互斥"直接对立。
    fn is_of_type(&self, v: &Value, type_id: u32) -> bool {
        // 闭包在**类型面**上就是函数（ADR-082）：`f as function`、`function`
        // 形参、`Kind::Func` 的类型号，都该认它。只有表示不同 —— 所以下面
        // 那条 `0x101 + kind` 的公式对它不成立，得先拦一下。
        if matches!(v, Value::Closure(_)) {
            return type_id == 0x101 + Kind::Func as u32;
        }
        // 用户类型（struct / enum）的编号是 `Unit.types` 的下标，与内建段不重叠。
        if let Value::Object(g) = v {
            return self
                .objects
                .get(*g)
                .is_some_and(|o| o.desc.type_id.0 == type_id);
        }
        // 宿主句柄（`#[rua::handle]`）：`Value::Host` 本身不带编号，槽里记的是
        // 宿主声明时给的类型名。按名字回查 descriptor —— 句柄在 `Unit.types`
        // 里是一个零字段的 `TypeKind::Handle`，存在的唯一理由就是这条比对。
        //
        // 比短名：宿主写 `Chunk`，脚本可能写 `world::Chunk`，同一份声明两种拼法。
        if let Value::Host(r) = v {
            let Some(unit) = self.unit.as_deref() else {
                return false;
            };
            let Some(slot) = self.host_slots.get(*r) else {
                return false;
            };
            fn short(s: &str) -> &str {
                s.rsplit("::").next().unwrap_or(s)
            }
            return unit.types.iter().any(|d| {
                d.type_id.0 == type_id && short(unit.symbol(d.name)) == short(slot.name)
            });
        }
        // `0x105` 是 `number`（`Ty::type_id()` 的 `BUILTIN + 5`）。它是**纯静态
        // 标注**：没有任何值带 `Kind::Number`（ADR-015），运行期只可能是 `Int`
        // 或 `Float`，所以这里特判一次，下面那条公式不再适用。
        // 内建段的静态号只有 `number` 有联合判定（`int` 与 `float` 都满足）。
        (type_id == 0x105 && matches!(v, Value::Int(_) | Value::Float(_)))
            // 内建类型的编号住在 `0x100` 段：`0x101 + Kind`，与 `Ty::type_id()`
            // 同一套。
            || 0x101 + v.kind() as u32 == type_id
    }

    #[inline(never)]
    fn op_is_type(&mut self, a: usize, b: usize, type_id: u32) {
        let ok = self.is_of_type(&self.stack[b], type_id);
        self.stack[a] = Value::Bool(ok);
    }

    /// `ConcatN`：`base..base+n` 连续槽拼成一个字符串。
    ///
    /// 一遍成型：字符串段先量长度估容量，标量直接写进结果缓冲。旧实现给
    /// 每段非字符串先 `display` 造一个 `String`、再 `alloc_owned` 进 arena、
    /// 再拷进结果 —— 一个 `"{i}:{s}"` 每轮多两次分配、一次 GC 槽，而中间
    /// 那份没有任何读者。
    #[inline(never)]
    fn op_concat_n(&mut self, unit: &Unit, dst: usize, base: usize, n: usize) {
        let mut cap = 0usize;
        for k in 0..n {
            match self.stack[base + k] {
                Value::Str(g) => {
                    cap += self.strings.get(g).map(|s| s.len()).unwrap_or(0);
                }
                Value::Int(_) | Value::Float(_) => cap += 24,
                _ => cap += 8,
            }
        }
        let mut out = String::with_capacity(cap);
        for k in 0..n {
            let v = self.stack[base + k].clone();
            match v {
                Value::Str(g) => {
                    if let Some(s) = self.strings.get(g) {
                        out.push_str(s);
                    }
                }
                Value::Int(i) => push_i64(&mut out, i),
                Value::Bool(x) => out.push_str(if x { "true" } else { "false" }),
                Value::None => out.push_str("None"),
                Value::Float(f) => out.push_str(&fmt_float(f)),
                // 对象/函数等：与 `to_string` 同一条路（有 `fmt` 就调它）
                other => {
                    let text = self.display_fmt(unit, &other);
                    out.push_str(&text);
                }
            }
        }
        let g = self.alloc_owned(out);
        self.stack[dst] = Value::Str(g);
    }

    #[inline(never)]
    /// 返回 `true` 表示"压了一帧，调用方接着跑那一帧"；`false` 表示这次调用
    /// **没有**压帧，返回值已经写进 `a`（外部函数指针就走这条，ADR-070）。
    fn op_call_dyn(
        &mut self,
        unit: &Unit,
        a: usize,
        argc: usize,
        c: usize,
        func: &mut Arc<Function>,
        ip: &mut usize,
    ) -> Result<bool, RuaError> {
        let callee_val = self.stack[c].clone();
        // 第三项是闭包捕获环境（ADR-082）：要铺到被调帧里参数之后的那几个槽。
        let (idx, want_args, ups) = match callee_val {
            Value::Func(FuncRef(idx)) => (idx, argc, Vec::new()),
            Value::Closure(g) => match self.closures.get(g) {
                Some(cl) => (cl.func, argc, cl.ups.clone()),
                None => {
                    return Err(self.err(&func, *ip, ErrorKind::HostError, "the closure reference is stale"));
                }
            },
            Value::Object(r) => {
                let Some(obj) = self.objects.get(r) else {
                    return Err(self.err(&func, *ip, ErrorKind::HostError, "the object reference is stale"));
                };
                let Some(m) = obj
                    .desc
                    .methods
                    .iter()
                    .find(|m| m.has_self && unit.symbol(m.name) == "call")
                else {
                    return Err(self.err(
                        &func,
                        *ip,
                        ErrorKind::TypeMismatch,
                        format!(
                            "`{}` is not callable: it has no `call` method taking self",
                            unit.symbol(obj.desc.name)
                        ),
                    ));
                };
                // 实参整体后移一格，把 self 放到参数 0 —— 这是唯一的数据搬运
                let base = a + 1;
                self.ensure(base + argc + 1);
                for i in (0..argc).rev() {
                    self.stack[base + 1 + i] = self.stack[base + i].clone();
                }
                self.stack[base] = Value::Object(r);
                (m.func.0, argc + 1, Vec::new())
            }
            other => {
                return Err(self.err(
                    &func,
                    *ip,
                    ErrorKind::TypeMismatch,
                    format!("the call target is not a function (it is {:?})", other.kind()),
                ));
            }
        };

        let Some(callee) = unit.functions.get(idx as usize) else {
            return Err(self.err(&func, *ip, ErrorKind::Arity, "the dynamic call target is not in the function table"));
        };
        if want_args != callee.params as usize {
            return Err(self.err(
                &func,
                *ip,
                ErrorKind::Arity,
                format!(
                    "`{}` takes {} argument(s), got {want_args}",
                    callee.name, callee.params
                ),
            ));
        }
        let new_base = (a + 1) as u32;
        self.ensure(new_base as usize + callee.frame_slots as usize);
        for slot in
            (new_base as usize + want_args)..(new_base as usize + callee.frame_slots as usize)
        {
            self.stack[slot] = Value::None;
        }
        // 捕获环境铺到参数之后的槽里 —— 编译期给它们排的就是 `params..params+n`
        // 这一段（ADR-082），所以这里不需要名字，只要顺序。
        debug_assert!(ups.len() <= callee.frame_slots as usize - want_args);
        for (i, v) in ups.into_iter().enumerate() {
            self.stack[new_base as usize + want_args + i] = v;
        }
        let callee = Arc::clone(callee);
        // 动态调用点真正的目标：devirtualize 的唯一依据（ADR-005 §6）。
        #[cfg(feature = "jit-hooks")]
        {
            let caller = self.frames[self.frames.len() - 1].func;
            if let Some(slot) = self
                .profiles
                .get_mut(caller)
                .and_then(|f| f.get_mut(*ip - 1))
            {
                slot.note_id(idx);
            }
        }
        self.frames.push(Frame {
            func: idx as usize,
            base: new_base,
            ret_ip: *ip as u32,
            ret_slot: a as u32,
        });
        *func = callee;
        *ip = 0;
        Ok(true)
    }

    /// `?`：值是 `None` 就上抛，其余原样透传（ADR-029）。
    ///
    /// **`?` 只管"没有值"**，不看类型。`Result` 是普通 enum，`Ok` / `Err`
    /// 由 `match` 处理 —— 早前这里还按 `$tag` 拆过 `Result`，那是把类型
    /// 当成了语法特权，已收掉。
    ///
    /// `inline(never)`：它留在主循环里会把解释器撑大、挤掉分派热点。
    #[inline(never)]
    fn try_propagate(
        &mut self,
        unit: &Unit,
        dst: usize,
        src: usize,
        func: &mut Arc<Function>,
        ip: &mut usize,
    ) -> Result<Option<Value>, RuaError> {
        match self.stack[src].clone() {
            Value::None => self.unwind(unit, Value::None, func, ip),
            other => {
                self.stack[dst] = other;
                Ok(None)
            }
        }
    }

    // ------------------------------------------------------------ 语义辅助

    /// `Op::ToInt`：数值转整数。`Float` 截断向零，`Int` 原样。
    ///
    /// `as i64` 在 Rust 里是 saturating：NaN → 0，超界钳到 i64 两端，不会 UB。
    /// 这不是"精度问题"，是**定义**——超出 i64 的浮点本来就没有整数表示。
    ///
    /// **必须 `#[inline(never)]`**：主循环体积是性能项（M3.6 两次实证，
    /// `TryPropagate` 内联 35→46 ms，`IsType` 内联 35→45 ms）。
    #[inline(never)]
    fn to_int(&self, src: usize, f: &Function, ip: usize) -> Result<Value, RuaError> {
        match &self.stack[src] {
            Value::Int(i) => Ok(Value::Int(*i)),
            Value::Float(x) => Ok(Value::Int(*x as i64)),
            other => Err(self.err(
                f,
                ip,
                ErrorKind::TypeMismatch,
                format!("`to_int` needs a number, found {:?}", other.kind()),
            )),
        }
    }

    /// `Op::ToFloat`：数值转浮点。`Int` 精确提升（i64 超出 f64 尾数时会丢低位，接受），
    /// `Float` 原样。
    #[inline(never)]
    fn to_float(&self, src: usize, f: &Function, ip: usize) -> Result<Value, RuaError> {
        match &self.stack[src] {
            Value::Float(x) => Ok(Value::Float(*x)),
            Value::Int(i) => Ok(Value::Float(*i as f64)),
            other => Err(self.err(
                f,
                ip,
                ErrorKind::TypeMismatch,
                format!("`to_float` needs a number, found {:?}", other.kind()),
            )),
        }
    }

    /// 内建类型编号 → 语言里的写法。编号契约见 `Ty::type_id()`：`0x101 + Kind`。
    /// 运行期值的类型名，只给错误文案用。
    fn value_type_name(v: &Value) -> &'static str {
        Self::builtin_type_name(0x101 + v.kind() as u32).unwrap_or("?")
    }

    fn builtin_type_name(type_id: u32) -> Option<&'static str> {
        Some(match type_id {
            0x101 => "None",
            0x102 => "bool",
            0x103 => "int",
            0x104 => "float",
            0x105 => "number",
            0x106 => "string",
            0x107 => "array",
            0x108 => "dict",
            0x109 => "object",
            0x10a => "function",
            0x10b => "type",
            0x10c => "future",
            // 闭包（ADR-082）：类型面上就是 `function`，只在错误文案里出现。
            0x10d => "function",
            // 列式容器（ADR-090）：脚本里叫 `column`，元素类型不参与这条判断。
            // 编号跟着 `Kind::Column`（15）走：`0x101 + 15`。
            0x110 => "column",
            _ => return None,
        })
    }

    /// `CheckNotNone` 失败时的错误（ADR-005 §3.1）。
    ///
    /// 判定在 arm 里（一次 tag 比较），这里只拼错误 —— span 查找要走 `lines`，
    /// 放进主循环没有理由。
    #[cold]
    #[inline(never)]
    fn null_access(&self, f: &Function, ip: usize) -> RuaError {
        self.err(
            f,
            ip,
            ErrorKind::NullAccess,
            "this value is None: the annotation is nullable (`T?`), so assert with `as T` or take the value out with `?` first",
        )
    }

    /// `CheckType`：标注的运行时兜底（ADR-004 §6.4、ADR-005 §3.4）。
    ///
    /// 只有**浅层**判断：是不是那个类型，不逐元素查容器（那是 `as` 的活）。
    /// 静态可证的位置编译期就不发这条指令，所以它只在"编译器不知道"的地方
    /// 出现：参数入口、标注变量赋值后、返回前。
    ///
    /// 抽成 `#[inline(never)]` 是 M3.6 规则：写进主循环的 `match` 里，
    /// 哪怕一次都不执行，也会因为主循环体积变大拖慢无关的数值循环
    /// （实测 `03_call` 从 +25% 变成 +37%）。
    #[inline(never)]
    fn op_check_type(
        &self,
        slot: usize,
        type_id: u32,
        unit: &Unit,
        func: &Function,
        ip: usize,
    ) -> Result<(), RuaError> {
        let v = &self.stack[slot];
        let ok = self.is_of_type(v, type_id);
        if ok {
            return Ok(());
        }
        let want = match Self::builtin_type_name(type_id) {
            Some(n) => n.to_string(),
            None => unit
                .types
                .iter()
                .find(|d| d.type_id.0 == type_id)
                .map(|d| unit.symbol(d.name).to_string())
                .unwrap_or_else(|| format!("#{type_id}")),
        };
        let got = match *v {
            Value::Object(g) => self
                .objects
                .get(g)
                .and_then(|o| unit.types.iter().find(|d| d.type_id == o.desc.type_id))
                .map(|d| unit.symbol(d.name).to_string()),
            _ => None,
        }
        .or_else(|| Self::builtin_type_name(0x101 + v.kind() as u32).map(str::to_string))
        .unwrap_or_else(|| format!("#{}", 0x101 + v.kind() as u32));
        Err(self.err(
            func,
            ip,
            ErrorKind::TypeMismatch,
            format!("the annotation says `{want}`, found `{got}`"),
        ))
    }

    fn err(&self, f: &Function, ip: usize, kind: ErrorKind, msg: impl Into<String>) -> RuaError {
        let span = f
            .locate(ip.saturating_sub(1) as u32)
            .map(|(line, col)| Span::new(0, 0, line, col))
            .unwrap_or_else(Span::empty);
        RuaError::new(kind, msg, span)
    }

    fn const_value(&mut self, f: &Function, idx: u32) -> Result<Value, RuaError> {
        Ok(match f.consts.at(idx) {
            Const::None => Value::None,
            Const::Bool(v) => Value::Bool(v),
            Const::Int(v) => Value::Int(v),
            Const::Float(v) => Value::Float(v),
            Const::Str(s) => {
                let text = f.consts.str_at(s);
                let r = match self.interned.get(text) {
                    Some(r) => *r,
                    None => {
                        let r = self.alloc_str(text);
                        self.interned.insert(text.to_string(), r);
                        r
                    }
                };
                Value::Str(r)
            }
            Const::Func(i) => Value::Func(FuncRef(i)),
            Const::Type(t) => Value::Type(rua_core::TypeId(t)),
        })
    }

    fn intern(&mut self, s: &str) -> GcRef {
        self.alloc_str(s)
    }

    /// 位运算（ADR-042）。单独一个函数、不并进 `arith`：`arith` 是每次
    /// `+`/`-` 都要进的，往它开头塞一个 `matches!` 判断就是给热路径加
    /// 一条分支 —— ADR-041 已经证明主循环对这点体积很敏感。
    ///
    /// 只认 int，不做隐式 float 截断：`3.9 & 1` 报错，比悄悄算成 `3 & 1`
    /// 好懂。移位按 ADR-005 §3.2 的口径：移量 ≥ 64 当全移出（0 / 符号位），
    /// 不 panic、不回绕；移量为负是用户写错了，报错。
    fn bitwise(
        &mut self,
        op: Op,
        lhs: &Value,
        rhs: &Value,
        f: &Function,
        ip: usize,
    ) -> Result<Value, RuaError> {
        let (Value::Int(x), Value::Int(y)) = (lhs, rhs) else {
            return Err(self.err(
                f,
                ip,
                ErrorKind::TypeMismatch,
                format!(
                    "`{}` only supports int, found {} and {}",
                    arith_symbol(op),
                    Self::value_type_name(lhs),
                    Self::value_type_name(rhs)
                ),
            ));
        };
        let (x, y) = (*x, *y);
        let v = match op {
            Op::BitAnd => x & y,
            Op::BitOr => x | y,
            Op::BitXor => x ^ y,
            Op::Shl | Op::Shr if y < 0 => {
                return Err(self.err(
                    f,
                    ip,
                    ErrorKind::TypeMismatch,
                    format!("the shift amount cannot be negative: {y}"),
                ));
            }
            Op::Shl => x.checked_shl(y as u32).unwrap_or(0),
            // 算术右移：负数补符号位（和 Rust `>>` 一致）
            Op::Shr => x
                .checked_shr(y as u32)
                .unwrap_or(if x < 0 { -1 } else { 0 }),
            _ => unreachable!("only the five bitwise ops come through here"),
        };
        Ok(Value::Int(v))
    }

    fn arith(
        &mut self,
        op: Op,
        lhs: &Value,
        rhs: &Value,
        f: &Function,
        ip: usize,
    ) -> Result<Value, RuaError> {
        use Value::{Float, Int};
        match (lhs, rhs) {
            (Int(x), Int(y)) => {
                let (x, y) = (*x, *y);
                // 溢出**报错**，不回绕（ADR-032）。
                //
                // 回绕是 C 的遗传病：`余额 - 价格` 在余额不够时变成天文数字，
                // 然后这个天文数字一路流到别的模块，报错点离现场几百行。
                // `wrapping_*` 还有个更坏的性质 —— 它在 debug 与 release 下
                // 行为一致，所以本地测不出来、上线才炸。
                //
                // 也**不 saturating**：夹紧把错误变成一个合法的数字，比回绕更难发现。
                let v = match op {
                    Op::Add => x.checked_add(y),
                    Op::Sub => x.checked_sub(y),
                    Op::Mul => x.checked_mul(y),
                    Op::Div => {
                        if y == 0 {
                            return Err(self.err(f, ip, ErrorKind::DivideByZero, "integer division by zero"));
                        }
                        // 只剩 `i64::MIN / -1` 这一种溢出
                        x.checked_div(y)
                    }
                    Op::Rem => {
                        if y == 0 {
                            return Err(self.err(
                                f,
                                ip,
                                ErrorKind::DivideByZero,
                                "integer remainder by zero",
                            ));
                        }
                        x.checked_rem(y)
                    }
                    _ => unreachable!(),
                };
                // 消息带上两个操作数：`x + y` 溢出时人是想看"哪个数、加到多大"，
                // 只说"溢出了"等于再跑一遍复现。
                match v {
                    Some(v) => Ok(Int(v)),
                    None => Err(self.err(
                        f,
                        ip,
                        ErrorKind::Overflow,
                        format!("`{x} {} {y}` is outside the 64-bit integer range", arith_symbol(op)),
                    )),
                }
            }
            (Int(_) | Float(_), Int(_) | Float(_)) => {
                let x = match lhs {
                    Int(v) => *v as f64,
                    Float(v) => *v,
                    _ => unreachable!(),
                };
                let y = match rhs {
                    Int(v) => *v as f64,
                    Float(v) => *v,
                    _ => unreachable!(),
                };
                let v = match op {
                    Op::Add => x + y,
                    Op::Sub => x - y,
                    Op::Mul => x * y,
                    Op::Div => x / y,
                    Op::Rem => x % y,
                    _ => unreachable!(),
                };
                Ok(Float(v))
            }
            (Value::Str(a), Value::Str(b)) if op == Op::Add => {
                // 之前是 `cloned()` 两份 + `format!` + `intern`：四次分配、
                // 三次拷贝。现在按精确长度一次分配，中间不产生临时串。
                let joined = {
                    let sa = self.strings.get(*a).map(|s| s.as_str()).unwrap_or("");
                    let sb = self.strings.get(*b).map(|s| s.as_str()).unwrap_or("");
                    let mut out = String::with_capacity(sa.len() + sb.len());
                    out.push_str(sa);
                    out.push_str(sb);
                    out
                };
                Ok(Value::Str(self.alloc_owned(joined)))
            }
            _ => Err(self.err(
                f,
                ip,
                ErrorKind::TypeMismatch,
                format!(
                    "`{}` does not support {:?} and {:?}",
                    op.mnemonic(),
                    lhs.kind(),
                    rhs.kind()
                ),
            )),
        }
    }

    fn compare(
        &self,
        op: Op,
        lhs: &Value,
        rhs: &Value,
        f: &Function,
        ip: usize,
    ) -> Result<bool, RuaError> {
        let ord = match (lhs, rhs) {
            (Value::Int(a), Value::Int(b)) => Some(a.cmp(b)),
            (Value::Int(a), Value::Float(b)) => (*a as f64).partial_cmp(b),
            (Value::Float(a), Value::Int(b)) => a.partial_cmp(&(*b as f64)),
            (Value::Float(a), Value::Float(b)) => a.partial_cmp(b),
            (Value::Str(a), Value::Str(b)) => {
                let sa = self.strings.get(*a);
                let sb = self.strings.get(*b);
                match (sa, sb) {
                    (Some(x), Some(y)) => Some(x.cmp(y)),
                    _ => None,
                }
            }
            (Value::Bool(a), Value::Bool(b)) => Some(a.cmp(b)),
            (Value::None, Value::None) => Some(std::cmp::Ordering::Equal),
            _ => None,
        };

        match op {
            Op::Eq | Op::Ne => {
                let eq = self.values_equal(lhs, rhs, 0);
                Ok(if op == Op::Eq { eq } else { !eq })
            }
            _ => {
                let Some(ord) = ord else {
                    return Err(self.err(
                        f,
                        ip,
                        ErrorKind::TypeMismatch,
                        format!("cannot compare {:?} and {:?}", lhs.kind(), rhs.kind()),
                    ));
                };
                Ok(match op {
                    Op::Lt => ord.is_lt(),
                    Op::Le => ord.is_le(),
                    Op::Gt => ord.is_gt(),
                    Op::Ge => ord.is_ge(),
                    _ => unreachable!(),
                })
            }
        }
    }

    /// `==` / `!=` 的语义（§8.5 修订）。
    ///
    /// **标量按值，结构体与数组按内容，字典暂按引用。**
    ///
    /// 早前这里对对象一律比 `GcRef`，于是 `P { x: 1 } == P { x: 1 }` 得 `false` ——
    /// 这是"静默给出错误答案"，比编译报错难查得多：用户会以为语言坏了，而不是
    /// 以为少写了一个 `impl`。它们本来就是值语义的结构，按字段比才是直觉。
    ///
    /// 字典不在此列：它的键比较要借 `strings`（`Str` 是 `GcRef`，两个内容相同的
    /// 字符串是不同引用），而且"相等"要先定是按键集合还是按插入顺序。语义没定死
    /// 之前按引用比，行为至少是自洽的。
    ///
    /// `depth` 防自引用：`struct Node { next: Node? }` 连成一个环时，比到 32 层就
    /// 退回引用比较。有限结构一定在几十层内比完，环一定撞上限。
    fn values_equal(&self, a: &Value, b: &Value, depth: u32) -> bool {
        match (a, b) {
            (Value::Int(x), Value::Int(y)) => x == y,
            (Value::Int(x), Value::Float(y)) => (*x as f64) == *y,
            (Value::Float(x), Value::Int(y)) => *x == (*y as f64),
            (Value::Float(x), Value::Float(y)) => x == y,
            (Value::Bool(x), Value::Bool(y)) => x == y,
            (Value::None, Value::None) => true,
            (Value::Str(x), Value::Str(y)) => self.strings.get(*x) == self.strings.get(*y),
            (Value::Array(x), Value::Array(y)) => {
                if x == y {
                    return true;
                }
                if depth >= 32 {
                    return false;
                }
                match (self.arrays.get(*x), self.arrays.get(*y)) {
                    (Some(p), Some(q)) => {
                        p.len() == q.len()
                            && p.iter()
                                .zip(q.iter())
                                .all(|(i, j)| self.values_equal(i, j, depth + 1))
                    }
                    _ => false,
                }
            }
            (Value::Object(x), Value::Object(y)) => {
                if x == y {
                    return true;
                }
                if depth >= 32 {
                    return false;
                }
                match (self.objects.get(*x), self.objects.get(*y)) {
                    (Some(p), Some(q)) => {
                        // 类型不同直接不等：两个不同 struct 的字段可能同形
                        p.desc.type_id == q.desc.type_id
                            && p.fields.len() == q.fields.len()
                            && p.fields
                                .iter()
                                .zip(q.fields.iter())
                                .all(|(i, j)| self.values_equal(i, j, depth + 1))
                    }
                    _ => false,
                }
            }
            // 句柄：同一个对象就是相等，不按槽号 —— `new_counter()` 造两个对象
            // 会各占一个槽，同一个 `Rc` 交出两次只占一个槽（`alloc_host` 去重），
            // 但它俩指的本来就是同一个实体。反过来，"长得一样"的两个宿主对象
            //（比如两个各开一份的文件）绝不能相等，所以只能比指针。
            (Value::Host(x), Value::Host(y)) => match (
                self.host_slots.get(*x),
                self.host_slots.get(*y),
            ) {
                (Some(p), Some(q)) => std::rc::Rc::ptr_eq(&p.obj, &q.obj),
                _ => x == y,
            },
            // 其余一律按引用：函数、类型、字典、Future
            (x, y) => x.gc_ref().is_some() && x.gc_ref() == y.gc_ref(),
        }
    }

    /// 调一个宿主函数。实参在 `base..base+argc`。
    ///
    /// 三条约定：
    /// 1. **实现按名字查**，`aux` 的高低只是下标；名字在 `Vm` 上缺席就是
    ///    "没注册"，报错里带名字，不猜。
    /// 2. 实参**按值传一份副本**：宿主拿到的是 `&[Value]`，它改不了脚本的栈。
    ///    要交回东西就走返回值（或 `host_*` 系列分配一个新值）。
    /// 3. 返回值写回由调用方（`Op::Call`）做，这里只管算。
    fn call_host(
        &mut self,
        unit: &Unit,
        idx: u32,
        base: usize,
        argc: usize,
        f: &Function,
        ip: usize,
    ) -> Result<Value, RuaError> {
        let Some(name) = unit.hosts.get(idx as usize) else {
            return Err(self.err(
                f,
                ip,
                ErrorKind::HostError,
                "the host index is outside `Unit::hosts`",
            ));
        };
        let Some(host) = self.hosts.get(*name).cloned() else {
            return Err(self.err(
                f,
                ip,
                ErrorKind::HostError,
                format!("host function `{name}` is not registered (`Vm::register`)"),
            ));
        };
        let args: Vec<Value> = self.stack[base..base + argc].to_vec();
        host(self, &args)
    }

    fn call_builtin(
        &mut self,
        unit: &Unit,
        b: Builtin,
        base: usize,
        argc: usize,
        f: &Function,
        ip: usize,
    ) -> Result<Value, RuaError> {
        if argc != b.arity() as usize {
            return Err(self.err(
                f,
                ip,
                ErrorKind::Arity,
                format!("builtin `{}` takes {} argument(s)", b.name(), b.arity()),
            ));
        }
        match b {
            Builtin::Print => {
                let v = self.stack[base].clone();
                let text = self.display_fmt(unit, &v);
                match &mut self.out {
                    Some(f) => f(&text),
                    None => println!("{text}"),
                }
                Ok(Value::None)
            }

            // `to_string(v)`：和 `print` 共用一套渲染，省得两边不一致。
            Builtin::ToStr => {
                let v = self.stack[base].clone();
                let text = self.display_fmt(unit, &v);
                let r = self.intern(&text);
                Ok(Value::Str(r))
            }

            // `reflect.type_of(v)`：v1 只认对象。内建类型（int / string / array）
            // 没有 descriptor，返回类型值也就没有意义 —— 直接报错，别给半个答案。
            Builtin::ReflectTypeOf => {
                let Value::Object(r) = self.stack[base].clone() else {
                    return Err(self.err(
                        f,
                        ip,
                        ErrorKind::TypeMismatch,
                        format!(
                            "`reflect.type_of` only supports objects, found {:?}",
                            self.stack[base].kind()
                        ),
                    ));
                };
                let Some(obj) = self.objects.get(r) else {
                    return Err(self.err(f, ip, ErrorKind::HostError, "the object reference is stale"));
                };
                Ok(Value::Type(obj.desc.type_id))
            }

            // 内建 `Implements(v, "Trait")`：查 descriptor 的 traits 表（只有 `has`/`dyn` 模式会发）。
            //
            // 非对象一律 false —— 这是**查询**，不是断言。断言由 `x has Shape`
            // 在 emit 层补一句 `Panic`，两者共用这一份判断，不会各说各话。
            Builtin::Implements => {
                let Value::Str(sr) = self.stack[base + 1].clone() else {
                    return Err(self.err(
                        f,
                        ip,
                        ErrorKind::TypeMismatch,
                        format!(
                            "the second argument of `reflect.implements` must be a trait name, found {:?}",
                            self.stack[base + 1].kind()
                        ),
                    ));
                };
                let Some(name) = self.strings.get(sr) else {
                    return Err(self.err(f, ip, ErrorKind::HostError, "the string reference is stale"));
                };
                let want: &str = name.as_str();
                let hit = match self.stack[base].clone() {
                    Value::Object(r) => match self.objects.get(r) {
                        Some(obj) => {
                            // 声明过的 trait 优先（`impl Add for X`）。
                            let declared = obj
                                .desc
                                .traits
                                .iter()
                                .any(|t| unit.symbol(t.trait_sym) == want);
                            if declared {
                                true
                            } else {
                                // 没声明也算：运算符 / `for` / `print` 这些**语法结构**
                                // 本来就只按方法名找（ADR-027、ADR-032），`has` 若只认
                                // 声明，同一个类型就会在 `+` 上能算、在 `has Add` 上是假
                                // —— 同一件事两个答案（ADR-034）。
                                //
                                // 只对 `syntactic` 那几条生效：`Drop` / `Debug` 没有语法
                                // 结构隐式调它们，凭一个同名方法就说"实现了"是在说假话。
                                match rua_core::descriptor::builtin_trait(want) {
                                    Some(t) if t.syntactic => {
                                        obj.desc.methods.iter().any(|md| {
                                            md.has_self && unit.symbol(md.name) == t.method
                                        })
                                    }
                                    _ => false,
                                }
                            }
                        }
                        None => false,
                    },
                    _ => false,
                };
                Ok(Value::Bool(hit))
            }

            // `reflect.name(t)`：type → 类型名。
            Builtin::ReflectName => {
                let desc = self.type_arg(unit, base, f, ip, "reflect.name")?;
                let full = unit.symbol(desc.name);
                // `reflect.name` 给短名：全名是编译器内部的身份标识
                let short = full.rsplit("::").next().unwrap_or(full);
                let r = self.intern(short);
                Ok(Value::Str(r))
            }

            // `reflect.fields(t)`：只给字段名。要类型的话单独查，别为一个 5 字段的
            // struct 造 5 个 `{ name, type }` 对象 —— 那 5 个对象还要 GC 收。
            Builtin::ReflectFields => {
                let desc = self.type_arg(unit, base, f, ip, "reflect.fields")?;
                let mut items = Vec::with_capacity(desc.fields.len());
                for fd in desc.fields {
                    let s = unit.symbol(fd.name);
                    items.push(Value::Str(self.intern(s)));
                }
                let r = self.alloc_array(items);
                Ok(Value::Array(r))
            }

            // `reflect.get(v, name)`：慢路径。缺字段 → `None`（和 `Dict` 缺键一致，            // §5.4）；v 不是对象 → 报错（那是类型 bug，藏起来查不出）。
            Builtin::ReflectGet => {
                let obj = self.stack[base].clone();
                let key = self.stack[base + 1].clone();
                let Value::Object(r) = obj else {
                    return Err(self.err(
                        f,
                        ip,
                        ErrorKind::TypeMismatch,
                        format!(
                            "the first argument of `reflect.get` must be an object, found {:?}",
                            self.stack[base].kind()
                        ),
                    ));
                };
                let Value::Str(k) = key else {
                    return Err(self.err(
                        f,
                        ip,
                        ErrorKind::TypeMismatch,
                        "the field name of `reflect.get` must be a string",
                    ));
                };
                let name = self
                    .strings
                    .get(k)
                    .map(|s| s.to_string())
                    .unwrap_or_default();
                let Some(o) = self.objects.get(r) else {
                    return Err(self.err(f, ip, ErrorKind::HostError, "the object reference is stale"));
                };
                for (i, fd) in o.desc.fields.iter().enumerate() {
                    if unit.symbol(fd.name) == name {
                        return Ok(o.fields[i].clone());
                    }
                }
                Ok(Value::None)
            }

            // 转换函数和指令走同一段逻辑：`to_int(1.9)` 与 `1.9` 上的 `ToInt` 等价
            Builtin::ToIntVal => self.to_int(base, f, ip),
            Builtin::ToFloatVal => self.to_float(base, f, ip),
        }
    }

    /// 取一个 `type` 实参并换成 descriptor。`base` 是第 0 个实参的槽。
    fn type_arg(
        &self,
        unit: &Unit,
        base: usize,
        f: &Function,
        ip: usize,
        who: &str,
    ) -> Result<&'static ClassDescriptor, RuaError> {
        let Value::Type(t) = self.stack[base].clone() else {
            return Err(self.err(
                f,
                ip,
                ErrorKind::TypeMismatch,
                format!(
                    "`{who}` needs a type argument, found {:?}",
                    self.stack[base].kind()
                ),
            ));
        };
        unit.type_by_id(t.0).ok_or_else(|| {
            self.err(
                f,
                ip,
                ErrorKind::HostError,
                format!("type index {} is not in the type table of this unit", t.0),
            )
        })
    }

    /// 内建类型上由宿主挂的方法（`"a,b".split(",")`）。
    ///
    /// 实现直接复用自由函数那一份：调用时把接收者塞进 `args[0]`，
    /// 于是 `s.split(sep)` 与 `string::split(s, sep)` 跑的是同一段代码。
    /// 参数个数先查再调 —— 实现按位置取 `args[1]`，少一个就是越界 panic。
    #[allow(clippy::too_many_arguments)]
    fn builtin_type_method(
        &mut self,
        ty: &'static str,
        frame_base: usize,
        a: usize,
        argc: usize,
        name: SymbolId,
        unit: &Unit,
        f: &Function,
        ip: usize,
    ) -> Result<Value, RuaError> {
        let base = frame_base + a + 1;
        let (_, func) = self.resolve_builtin_method(ty, name, argc, unit, f, ip)?;
        // 参数一般 0–2 个，为这点东西每次分配一个 `Vec` 不值。
        // 6 个以内走栈上数组，超了才回落到堆。
        let n = argc + 1;
        if n <= 6 {
            let mut buf: [Value; 6] = std::array::from_fn(|_| Value::None);
            buf[0] = self.stack[base].clone();
            for i in 0..argc {
                buf[i + 1] = self.stack[base + 1 + i].clone();
            }
            func(self, &buf[..n])
        } else {
            let mut args: Vec<Value> = Vec::with_capacity(n);
            args.push(self.stack[base].clone());
            for i in 0..argc {
                args.push(self.stack[base + 1 + i].clone());
            }
            func(self, &args)
        }
    }

    /// 查一个内建类型方法并校验参数个数。**错误语义只有这一份**：逐元素路径
    /// 与融合批量路径都调它，所以"没有这个方法"/"参数个数不对"报的字一样。
    ///
    /// 融合路径要在循环外解析一次，靠的就是把它单独拿出来。
    fn resolve_builtin_method(
        &mut self,
        ty: &'static str,
        name: SymbolId,
        argc: usize,
        unit: &Unit,
        f: &Function,
        ip: usize,
    ) -> Result<(usize, HostFn), RuaError> {
        let who = unit.symbol(name);
        let Some((want, func)) = self.method_entry(ty, who) else {
            // 只说"这个类型没有这个方法"。以前这里还挂一句"宿主没挂这个实现，
            // `rua-std` 的 `install` 要跑过" —— 对"忘了 install"有帮助，但对
            // "方法根本不存在"（`for x in 3` 里的 `next`）是把人往错方向带。
            // 现在静态层已经能点出绝大多数写错的方法名，运行期说事实就够。
            return Err(self.err(
                f,
                ip,
                ErrorKind::FieldNotFound,
                format!("`{ty}` has no method `{who}`"),
            ));
        };
        if argc != want {
            return Err(self.err(
                f,
                ip,
                ErrorKind::Arity,
                format!("`{ty}.{who}` takes {want} argument(s), got {argc}"),
            ));
        }
        Ok((want, func))
    }

    /// 数组方法。`base` 是接收者所在的槽（`a+1`），参数从 `base+1` 起。
    ///
    /// 为什么在 VM 里按名字查表而不是走 descriptor：`array` 是内建类型，
    /// 没有 `ClassDescriptor`，也不该为它造一个 —— 它的"方法"其实是语言运行时
    /// 的一部分，和 `print` 同级。
    #[allow(clippy::too_many_arguments)]
    /// `array.map_filter` —— 见 `array_method` 的分派表。
    // ------------------------------------------------------------ 闭包体融合
    //
    // 见 `fuse.rs` 与 ADR-088。这里只放"怎么执行计划"，判定与报告在 `fuse` 里 ——
    // 判定只有一个来源，`rua disasm` 和 VM 看到的是同一个结论。

    /// 取（并缓存）某个函数的融合计划。`None` = 不可融合，调用方走原路径。
    fn fused_plan(&mut self, unit: &Unit, idx: usize) -> Option<fuse::Fused> {
        if let Some(hit) = self.fuse_cache.get(&idx) {
            return hit.clone();
        }
        let plan = unit
            .functions
            .get(idx)
            .and_then(|f| fuse::analyze(f).ok());
        self.fuse_cache.insert(idx, plan.clone());
        plan
    }

    /// 取（并缓存）某个函数的就地更新计划（`column.update`）。`None` = 不可融合。
    fn update_plan(&mut self, unit: &Unit, idx: usize) -> Option<fuse::UpdatePlan> {
        if let Some(hit) = self.update_cache.get(&idx) {
            return hit.clone();
        }
        let plan = unit
            .functions
            .get(idx)
            .and_then(|f| fuse::analyze_update(f).ok());
        self.update_cache.insert(idx, plan.clone());
        plan
    }

    /// 这份计划能不能用在**这批元素**上：每个元素都有宿主方法表、且是**同一个类型**。
    ///
    /// 同一类型是硬条件，不是优化：方法解析要在循环外做一次，只有类型一致才成立。
    /// 混批（`Counter` 和 `Bullet` 在一个数组里）整体回退 —— 也不做"前半段融合、
    /// 后半段解释"，那种"融了哪几条"没法推理。
    ///
    /// 值投影对象还要多查一步：**脚本自己的 `impl` 优先**（和解释器的分派顺序一致），
    /// 被覆盖了就不能融合，否则批量路径会调到宿主那份实现上。
    fn fused_applicable(
        &self,
        unit: &Unit,
        plan: &fuse::Fused,
        items: &[Value],
    ) -> Option<FusedTarget> {
        let needs_calls = plan.has_calls();
        let mut ty: Option<&'static str> = None;
        let mut desc: Option<&'static crate::ClassDescriptor> = None;
        let mut owner_name: Option<&'static str> = None;
        for it in items {
            // 元素是对象时记下 `desc`：字段读要用它取字段下标（**没有调用时不需要
            // 宿主类型名，普通脚本 struct 也就有了资格** —— 这是这一层最要紧的放宽，
            // 宿主导出类型的数量是有限的），有调用时它还要再挡一次脚本 `impl` 遮蔽。
            if let Value::Object(r) = it {
                let obj = self.objects.get(*r)?;
                match desc {
                    None => {
                        desc = Some(obj.desc);
                        owner_name = Some(obj.name);
                    }
                    Some(prev) if std::ptr::eq(prev, obj.desc) => {}
                    Some(_) => return None,
                }
            } else if plan.has_fields() {
                // 字段读只对**对象**成立（句柄没有字段表）。
                return None;
            }
            if !needs_calls {
                continue;
            }
            let name = self.receiver_type_name(unit, it)?;
            match ty {
                None => ty = Some(name),
                Some(t) if std::ptr::eq(t, name) => {}
                Some(_) => return None,
            }
        }
        if needs_calls && let Some(d) = desc {
            for step in &plan.steps {
                let fuse::Step::Call(c) = step else { continue };
                if d.methods
                    .iter()
                    .any(|m| m.name == SymbolId(c.sym) && m.has_self)
                {
                    return None;
                }
            }
        }
        Some(FusedTarget {
            ty,
            desc,
            owner_name,
        })
    }

    /// 能不能走批量内核 + 走了就返回每个元素的结果。`None` = 判不出来，回退。
    ///
    /// 五个消费者（`map` / `filter` / `for_each` / `sort_by` / `flat_map`）只差**收集方式**，
    /// 取数这一层共用：谁想加一个内建，写的是"怎么收集"，不该再抄一遍门禁。
    /// `needs_value` = 这个内建要读闭包的返回值（`for_each` 不要）。
    fn fused_values(
        &mut self,
        unit: &Unit,
        idx: usize,
        ups: &[Value],
        items: &[Value],
        needs_value: bool,
    ) -> Result<Option<Vec<Value>>, RuaError> {
        let Some(plan) = self.fused_plan(unit, idx) else {
            return Ok(None);
        };
        // 折叠计划是另一个形状（结果是一个值，不是一批值），由 `fused_fold` 接。
        if plan.fold().is_some() {
            return Ok(None);
        }
        if needs_value && plan.result.is_none() {
            return Ok(None);
        }
        if plan.captures_needed() > ups.len() {
            return Ok(None);
        }
        let Some(target) = self.fused_applicable(unit, &plan, items) else {
            return Ok(None);
        };
        let Some(func) = unit.functions.get(idx).map(Arc::clone) else {
            return Ok(None);
        };
        Ok(Some(
            self.run_fused(unit, &plan, &target, &func, ups, items)?,
        ))
    }

    /// `reduce` 的融合入口：能融就折成一个值，判不出来给 `None`。
    fn fused_fold(
        &mut self,
        unit: &Unit,
        idx: usize,
        ups: &[Value],
        items: &[Value],
        init: Value,
    ) -> Result<Option<Value>, RuaError> {
        let Some(plan) = self.fused_plan(unit, idx) else {
            return Ok(None);
        };
        if plan.fold().is_none() {
            return Ok(None);
        }
        if plan.captures_needed() > ups.len() {
            return Ok(None);
        }
        let Some(target) = self.fused_applicable(unit, &plan, items) else {
            return Ok(None);
        };
        let Some(func) = unit.functions.get(idx).map(Arc::clone) else {
            return Ok(None);
        };
        Ok(Some(self.run_fused_fold(
            unit, &plan, &target, &func, ups, items, init,
        )?))
    }

    /// 批量内核：按计划把每个元素过一遍，返回每个元素的结果。
    ///
    /// 和 `array_map_filter` 的区别只有两点：**不开帧、不进解释器**，
    /// 以及方法解析 / 字段下标从"每元素一次"提到"每批一次"。方法查找、参数个数
    /// 校验、错误位置全部走 `resolve_method`，所以报错内容和逐元素路径逐字相同。
    ///
    /// # 与 GC 的契约（改动前必读）
    ///
    /// `out` 与 `buf` 是 Rust 堆上的 `Vec<Value>`，**不在 GC 根里**（根只有寄存器栈、
    /// 字面量去重表、挂起的协程）。这里之所以不悬垂，靠的是三条同时成立：
    ///
    /// 1. `collect()` 只在解释器主循环的**两条指令之间**调用（`execute` 顶部的安全点）；
    /// 2. 本函数是在一条 `CallBuiltin` 的处理**中间**跑完的，中途回不到那个安全点；
    /// 3. 本函数体内没有任何 `GcCheck` —— 那会把"批内分配超过阈值"变成一次扫描。
    ///
    /// 三者缺一，`out` 里已经算好、还没交给栈槽的值就会被静默收掉（读到空串 / `None`，
    /// 不报错）。`crates/rua/tests/fuse_gc.rs` 把这条钉住了：它在批内分配 5000 个
    /// 字符串跨过 `DEFAULT_GC_THRESHOLD`，一旦内核中途扫描就会读到错值。
    /// **要给这里加安全点，先把 `out` / `buf` 登记成临时根。**
    fn run_fused(
        &mut self,
        unit: &Unit,
        plan: &fuse::Fused,
        target: &FusedTarget,
        func: &Function,
        ups: &[Value],
        items: &[Value],
    ) -> Result<Vec<Value>, RuaError> {
        let (prepared, mut buf) = self.prepare_fused(unit, plan, target, func, ups)?;

        self.fused_runs += 1;

        let mut out = Vec::with_capacity(items.len());
        for it in items {
            match self.eval_steps(&prepared, &mut buf, it, plan.result) {
                Ok(v) => out.push(v),
                Err(e) => return Err(e),
            }
        }
        Ok(out)
    }

    /// 折叠内核（`reduce`）：跑完元素上的步骤，把结果按算子折进累积值。
    ///
    /// 算术语义**不在这里实现** —— 交给 `Vm::arith`，和解释器执行 `Op::Add` 是
    /// 同一份代码，所以溢出报错、字符串拼接、数组拼接、错误位置全都一致。
    fn run_fused_fold(
        &mut self,
        unit: &Unit,
        plan: &fuse::Fused,
        target: &FusedTarget,
        func: &Function,
        ups: &[Value],
        items: &[Value],
        init: Value,
    ) -> Result<Value, RuaError> {
        let Some(fold) = plan.fold().copied() else {
            return Err(RuaError::new(
                ErrorKind::HostError,
                "fusion plan has no fold operator".to_string(),
                Span::empty(),
            ));
        };
        let (prepared, mut buf) = self.prepare_fused(unit, plan, target, func, ups)?;

        self.fused_runs += 1;

        let mut acc = init;
        for it in items {
            // 折叠的另一个操作数：元素本身（`a + b`）或元素上跑完各步的结果（`a + p.hp`）。
            // 前者时 `plan.steps` 里只有那一条算子，`prepared` 是空的。
            let v = match fold.value {
                fuse::FoldValue::Element => it.clone(),
                fuse::FoldValue::LastStep => self.eval_steps(&prepared, &mut buf, it, plan.result)?,
            };
            // `acc_first` 不是装饰：`-` / 字符串拼接不满足交换律。
            acc = if fold.acc_first {
                self.arith(fold.op, &acc, &v, func, fold.ip as usize)?
            } else {
                self.arith(fold.op, &v, &acc, func, fold.ip as usize)?
            };
        }
        Ok(acc)
    }

    /// 整批预处理一次：方法目标、实参（常量 + 捕获）、字段下标。
    ///
    /// `Prepared` 与 `plan.steps` 一一对应 —— 折叠算子不进 `prepared`（它由
    /// `run_fused_fold` 自己消费），而折叠计划的 `result` 恒为 `None`，
    /// 所以下标不会错位。
    fn prepare_fused(
        &mut self,
        unit: &Unit,
        plan: &fuse::Fused,
        target: &FusedTarget,
        func: &Function,
        ups: &[Value],
    ) -> Result<(Vec<Prepared>, Vec<Value>), RuaError> {
        // `ip` 用**第一步**的位置：整批只可能因为闭包体本身写错而失败，
        // 那第一处就是最该指的地方。
        let first_ip = plan.steps.first().map(|s| s.ip() as usize).unwrap_or(0);

        let mut prepared: Vec<Prepared> = Vec::with_capacity(plan.steps.len());
        let mut max_args = 0usize;
        for step in &plan.steps {
            match step {
                fuse::Step::Fold(_) => {}
                fuse::Step::Field(fld) => {
                    let Some(desc) = target.desc else {
                        // 判定层已经保证带字段读的计划必有 desc（否则不会返回
                        // `Some`）。走到这里是内部不一致，不静默取错字段。
                        return Err(RuaError::new(
                            ErrorKind::HostError,
                            "fusion plan reads a field, but the batch has no descriptor".to_string(),
                            Span::empty(),
                        ));
                    };
                    let sym = SymbolId(fld.sym);
                    let Some(idx) = desc.fields.iter().position(|x| x.name == sym) else {
                        let owner = target
                            .owner_name
                            .unwrap_or_else(|| unit.symbol(desc.name));
                        return Err(RuaError::new(
                            ErrorKind::FieldNotFound,
                            format!("`{owner}` has no field `{}`", unit.symbol(sym)),
                            Span::empty(),
                        ));
                    };
                    prepared.push(Prepared::Field(idx));
                }
                fuse::Step::Call(c) => {
                    let mut row = Vec::with_capacity(c.args.len());
                    for a in &c.args {
                        let v = match a {
                            fuse::Arg::Const(ci) => self.const_value(func, *ci)?,
                            fuse::Arg::Bool(b) => Value::Bool(*b),
                            fuse::Arg::Capture(k) => match ups.get(*k as usize) {
                                Some(v) => v.clone(),
                                None => {
                                    // 调用方已经用 `captures_needed` 挡过，走到这里是
                                    // 计划与闭包对不上（内部不一致），不能静默读错格。
                                    return Err(RuaError::new(
                                        ErrorKind::HostError,
                                        format!("fusion plan reads capture #{k}, but the closure has {}", ups.len()),
                                        Span::empty(),
                                    ));
                                }
                            },
                        };
                        row.push(v);
                    }
                    max_args = max_args.max(row.len());
                    let ty = target.ty.unwrap_or("any");
                    let (_, hf) = self.resolve_builtin_method(
                        ty,
                        SymbolId(c.sym),
                        row.len(),
                        unit,
                        func,
                        first_ip,
                    )?;
                    prepared.push(Prepared::Call { hf, args: row });
                }
            }
        }

        // 接收者与实参放在**栈外的本地缓冲**里，不碰 `self.stack` —— 后者要
        // `ensure` 扩容、还要按帧基址算偏移，批量路径不需要这些。
        // 一批只分配一次，不是一元素一次。
        Ok((prepared, vec![Value::None; max_args + 1]))
    }

    /// 一个元素按计划走一遍，返回它这一步应该产出的值。
    ///
    /// `result` = `Some(i)` 取第 i 步的值；`None` 取**最后一步**的值
    /// （折叠计划用得上，`for_each` 里这个值反正会被丢掉）。
    fn eval_steps(
        &mut self,
        prepared: &[Prepared],
        buf: &mut [Value],
        it: &Value,
        result: Option<usize>,
    ) -> Result<Value, RuaError> {
        let mut res = Value::None;
        for (i, p) in prepared.iter().enumerate() {
            let v = match p {
                Prepared::Field(idx) => {
                    let Value::Object(r) = it else {
                        unreachable!("判定层挡过非对象")
                    };
                    match self.objects.get(*r) {
                        Some(o) => o.fields[*idx].clone(),
                        None => {
                            return Err(RuaError::new(
                                ErrorKind::HostError,
                                "the object reference is stale".to_string(),
                                Span::empty(),
                            ));
                        }
                    }
                }
                Prepared::Call { hf, args } => {
                    buf[0] = it.clone();
                    for (k, a) in args.iter().enumerate() {
                        buf[k + 1] = a.clone();
                    }
                    hf(self, &buf[..args.len() + 1])?
                }
            };
            if result == Some(i) {
                return Ok(v);
            }
            res = v;
        }
        Ok(res)
    }

    fn array_map_filter(&mut self, r: GcRef, base: usize, who: &str, unit: &Unit, f: &Function, ip: usize) -> Result<Value, RuaError> {
        let fv = self.stack[base + 1].clone();
        let Some((idx, ups)) = self.callable_of(&fv) else {
            return Err(self.err(
                f,
                ip,
                ErrorKind::TypeMismatch,
                format!(
                    "`array.{who}(f)` needs a function, found {}",
                    Self::value_type_name(&fv)
                ),
            ));
        };
        // 元素先整体拷出来：`run_nested` 要 `&mut self`，而 `arrays`
        // 的不可变借用不能跨过它。`Value` 是 16 字节标签，拷贝很便宜。
        let items: Vec<Value> = self.arrays.get(r).map(|v| v.to_vec()).unwrap_or_default();

        // 融合快路径（ADR-088）：闭包体是"一串方法调用 / 字段读"时整批取数，
        // 不开帧、不进解释器。`map` / `filter` / `for_each` 的差别只在**收集方式**
        // （收结果 / 按真假收元素 / 全丢），取数共用 `fused_values`。
        if who == "map" || who == "filter" || who == "for_each" {
            let needs_value = who != "for_each";
            if let Some(vals) = self.fused_values(unit, idx, &ups, &items, needs_value)? {
                match who {
                    "for_each" => return Ok(Value::None),
                    "map" => return Ok(Value::Array(self.alloc_array(vals))),
                    _ => {}
                }
                // `filter`：保留让闭包返回 `true` 的元素，其它真假值按逐元素路径同一套
                // 规则处理 —— 包括"返回的不是 bool 就报错"，报的位置也一致。
                let mut kept: Vec<Value> = Vec::with_capacity(vals.len());
                for (it, v) in items.iter().zip(vals) {
                    match v {
                        Value::Bool(true) => kept.push(it.clone()),
                        Value::Bool(false) => {}
                        other => {
                            return Err(self.err(
                                f,
                                ip,
                                ErrorKind::TypeMismatch,
                                format!(
                                    "`array.filter` needs a function returning bool, found {}",
                                    Self::value_type_name(&other)
                                ),
                            ));
                        }
                    }
                }
                return Ok(Value::Array(self.alloc_array(kept)));
            }
        }

        let mut out: Vec<Value> = Vec::with_capacity(items.len());
        for it in items {
            let got = self.run_nested(unit, idx, &ups, std::slice::from_ref(&it))?;
            match who {
                "filter" => match got {
                    Value::Bool(true) => out.push(it),
                    Value::Bool(false) => {}
                    other => {
                        return Err(self.err(
                            f,
                            ip,
                            ErrorKind::TypeMismatch,
                            format!(
                                "`array.filter` needs a function returning bool, found {}",
                                Self::value_type_name(&other)
                            ),
                        ));
                    }
                },
                // 只要副作用，结果丢弃（`for_each` 没有返回值）。
                "for_each" => {}
                _ => out.push(got),
            }
        }
        if who == "for_each" {
            return Ok(Value::None);
        }
        Ok(Value::Array(self.alloc_array(out)))
    }

    /// `array.flat_map` —— 见 `array_method` 的分派表。
    fn array_flat_map(&mut self, r: GcRef, base: usize, unit: &Unit, f: &Function, ip: usize) -> Result<Value, RuaError> {
        let fv = self.stack[base + 1].clone();
        let Some((idx, ups)) = self.callable_of(&fv) else {
            return Err(self.err(
                f,
                ip,
                ErrorKind::TypeMismatch,
                format!(
                    "`array.flat_map(f)` needs a function, found {}",
                    Self::value_type_name(&fv)
                ),
            ));
        };
        let items: Vec<Value> =
            self.arrays.get(r).map(|v| v.to_vec()).unwrap_or_default();
        let mut out: Vec<Value> = Vec::with_capacity(items.len());
        // 融合快路径（ADR-088）：只有"闭包返回的就是元素身上那个数组"（`flat_map(|t| t.items)`）
        // 才判得出来 —— 闭包里写 `[a, b]` 是 `NewArray` + `ArrayPush` 一串指令，不在白名单。
        // 拼平的那一段两种路径共用，所以就算闭包判不出来，`run_nested` 也只是回到原路。
        let fused = self.fused_values(unit, idx, &ups, &items, true)?;
        let produced: Vec<Value> = match fused {
            Some(vals) => vals,
            None => {
                let mut vals = Vec::with_capacity(items.len());
                for it in items {
                    vals.push(self.run_nested(unit, idx, &ups, std::slice::from_ref(&it))?);
                }
                vals
            }
        };
        for got in produced {
            match got {
                Value::Array(g) => {
                    if let Some(part) = self.arrays.get(g) {
                        out.extend(part.iter().cloned());
                    }
                }
                other => {
                    return Err(self.err(
                        f,
                        ip,
                        ErrorKind::TypeMismatch,
                        format!(
                            "`array.flat_map` needs a function returning an array, found {}",
                            Self::value_type_name(&other)
                        ),
                    ));
                }
            }
        }
        Ok(Value::Array(self.alloc_array(out)))
    }

    /// `array.sort` —— 见 `array_method` 的分派表。
    fn array_sort(&mut self, r: GcRef, base: usize, argc: usize, unit: &Unit, f: &Function, ip: usize) -> Result<Value, RuaError> {
        let items: Vec<Value> = self.arrays.get(r).map(|v| v.to_vec()).unwrap_or_default();
        let sorted = if argc == 0 {
            self.natural_sort(items, f, ip)?
        } else {
            let fv = self.stack[base + 1].clone();
            let Some((idx, ups)) = self.callable_of(&fv) else {
                return Err(self.err(
                    f,
                    ip,
                    ErrorKind::TypeMismatch,
                    format!(
                        "`array.sort(cmp)` needs a function, found {}",
                        Self::value_type_name(&fv)
                    ),
                ));
            };
            // 二分**插入**排序：比较要进 VM 跑脚本，`sort_by` 的闭包
            // 里拿不到 `&mut self`。比较次数 O(n log n)，移动 O(n²)，
            // 但移动的是 16 字节的 `Value`，比一次解释器调用便宜得多。
            let mut sorted: Vec<Value> = Vec::with_capacity(items.len());
            for v in items {
                let (mut lo, mut hi) = (0usize, sorted.len());
                while lo < hi {
                    let mid = (lo + hi) / 2;
                    let c = self.call_cmp(unit, idx, &ups, &v, &sorted[mid], f, ip)?;
                    // 相等时插到后面 —— 这样是稳定排序
                    if c < 0 {
                        hi = mid;
                    } else {
                        lo = mid + 1;
                    }
                }
                sorted.insert(lo, v);
            }
            sorted
        };
        match self.arrays.get_mut(r) {
            Some(vec) => {
                *vec = sorted;
                Ok(Value::None)
            }
            None => Err(self.err(f, ip, ErrorKind::HostError, "the array reference is stale")),
        }
    }

    /// `array.sort_by` —— 见 `array_method` 的分派表。
    fn array_sort_by(&mut self, r: GcRef, base: usize, unit: &Unit, f: &Function, ip: usize) -> Result<Value, RuaError> {
        let items: Vec<Value> = self.arrays.get(r).map(|v| v.to_vec()).unwrap_or_default();
        let fv = self.stack[base + 1].clone();
        let Some((idx, ups)) = self.callable_of(&fv) else {
            return Err(self.err(
                f,
                ip,
                ErrorKind::TypeMismatch,
                format!(
                    "`array.sort_by(key)` needs a function, found {}",
                    Self::value_type_name(&fv)
                ),
            ));
        };
        let mut keyed: Vec<(SortKey, Value)> = Vec::with_capacity(items.len());
        // 融合快路径（ADR-088）：排序键就是"每个元素算一个值"，和 `map` 是同一件事。
        // 批量取键之后再走同一条 `sort_key` / `check_one_class` / 稳定排序 —— 排序本身
        // 一次都没被跳过，省的是每元素一次开帧进解释器。
        match self.fused_values(unit, idx, &ups, &items, true)? {
            Some(keys) => {
                for (it, kv) in items.into_iter().zip(keys) {
                    let k = self.sort_key(&kv, f, ip, "the key function of `array.sort_by(key)`")?;
                    keyed.push((k, it));
                }
            }
            None => {
                for it in items {
                    let kv = self.run_nested(unit, idx, &ups, std::slice::from_ref(&it))?;
                    let k = self.sort_key(&kv, f, ip, "the key function of `array.sort_by(key)`")?;
                    keyed.push((k, it));
                }
            }
        }
        let keys: Vec<SortKey> = keyed.iter().map(|(k, _)| k.clone()).collect();
        self.check_one_class(&keys, f, ip, "`array.sort_by(key)`")?;
        // 稳定排序：键相同的元素保持原来的先后
        keyed.sort_by(|(a, _), (b, _)| Self::cmp_sort_key(a, b));
        let sorted: Vec<Value> = keyed.into_iter().map(|(_, v)| v).collect();
        match self.arrays.get_mut(r) {
            Some(vec) => {
                *vec = sorted;
                Ok(Value::None)
            }
            None => Err(self.err(f, ip, ErrorKind::HostError, "the array reference is stale")),
        }
    }

    /// `array.insert` —— 见 `array_method` 的分派表。
    fn array_insert(&mut self, r: GcRef, base: usize, f: &Function, ip: usize) -> Result<Value, RuaError> {
        let at = self.stack[base + 1].clone();
        let v = self.stack[base + 2].clone();
        let Value::Int(i) = at else {
            return Err(self.err(
                f,
                ip,
                ErrorKind::TypeMismatch,
                "the `insert` position must be int",
            ));
        };
        // 先量长度、判越界，再拿可变借用：借用一旦活到 `self.err` 就冲突。
        let len = self.arrays.get(r).map(|v| v.len()).unwrap_or(0);
        if i < 0 || i as usize > len {
            return Err(self.err(
                f,
                ip,
                ErrorKind::IndexOutOfBounds,
                format!("insert position {i} is out of bounds (length {len})"),
            ));
        }
        match self.arrays.get_mut(r) {
            Some(vec) => {
                // 允许插在末尾（`i == len`），这与 `push` 等价
                vec.insert(i as usize, v);
                Ok(Value::None)
            }
            None => Err(self.err(f, ip, ErrorKind::HostError, "the array reference is stale")),
        }
    }

    /// `array.remove` —— 见 `array_method` 的分派表。
    fn array_remove(&mut self, r: GcRef, base: usize, f: &Function, ip: usize) -> Result<Value, RuaError> {
        let at = self.stack[base + 1].clone();
        let Value::Int(i) = at else {
            return Err(self.err(
                f,
                ip,
                ErrorKind::TypeMismatch,
                "the `remove` position must be int",
            ));
        };
        let len = self.arrays.get(r).map(|v| v.len()).unwrap_or(0);
        if i < 0 || i as usize >= len {
            return Err(self.err(
                f,
                ip,
                ErrorKind::IndexOutOfBounds,
                format!("remove position {i} is out of bounds (length {len})"),
            ));
        }
        match self.arrays.get_mut(r) {
            Some(vec) => Ok(vec.remove(i as usize)),
            None => Err(self.err(f, ip, ErrorKind::HostError, "the array reference is stale")),
        }
    }

    fn array_method(
        &mut self,
        frame_base: usize,
        a: usize,
        argc: usize,
        name: SymbolId,
        unit: &Unit,
        f: &Function,
        ip: usize,
    ) -> Result<Value, RuaError> {
        let base = frame_base + a + 1;
        let Value::Array(r) = self.stack[base].clone() else {
            return Err(self.err(f, ip, ErrorKind::TypeMismatch, "array methods need an array"));
        };
        let who = unit.symbol(name);

        // 先做参数个数检查，再动手 —— 半途改了一半才发现参数错是最难查的。
        //
        // 这张表和下面的 `match who` 是两张独立的表，新增方法要两处都加：
        // 只加在下面会被这里的 `other` 挡成"没有这个方法"，只加在这里则会撞到
        // 下面那个 `_ => unreachable!`。
        let want: (usize, usize) = match who {
            "len" | "pop" | "to_column" => (0, 0),
            // `sort()` 自然序，`sort(cmp)` 自定义比较器（ADR-044）
            "sort" => (0, 1),
            // `sort_by(key)`：给每个元素算一个排序键，再按键自然序排（ADR-080）
            "sort_by" => (1, 1),
            "push" | "contains" | "remove" | "map" | "filter" | "for_each" | "flat_map" => (1, 1),
            // `reduce(init, f)`：`f(累积, 元素)`，空数组直接给 `init`
            "reduce" => (2, 2),
            "insert" => (2, 2),
            other => {
                return Err(self.err(
                    f,
                    ip,
                    ErrorKind::FieldNotFound,
                    format!(
                        "array has no method `{other}` (available: len / push / pop / contains / insert / remove / map / filter / for_each / flat_map / reduce / sort / sort_by / to_column)"
                    ),
                ));
            }
        };
        if argc < want.0 || argc > want.1 {
            let asked = if want.0 == want.1 {
                format!("{} argument(s)", want.0)
            } else {
                format!("{}..{} arguments", want.0, want.1)
            };
            return Err(self.err(
                f,
                ip,
                ErrorKind::Arity,
                format!("`array.{who}` takes {asked}, got {argc}"),
            ));
        }

        match who {
            "len" => Ok(Value::Int(
                self.arrays.get(r).map(|v| v.len()).unwrap_or(0) as i64
            )),
            "push" => {
                let v = self.stack[base + 1].clone();
                match self.arrays.get_mut(r) {
                    Some(vec) => {
                        vec.push(v);
                        Ok(Value::None)
                    }
                    None => Err(self.err(f, ip, ErrorKind::HostError, "the array reference is stale")),
                }
            }
            "pop" => match self.arrays.get_mut(r) {
                Some(vec) => Ok(vec.pop().unwrap_or(Value::None)),
                None => Err(self.err(f, ip, ErrorKind::HostError, "the array reference is stale")),
            },
            // `array<P>.to_column()`：翻成列式（ADR-090）。这一步是真的搬数据 ——
            // 之后整批读字段才便宜。元素必须同类型，理由在 `array_to_column` 里。
            "to_column" => self.array_to_column(r, f, ip),
            "contains" => {
                let want = self.stack[base + 1].clone();
                match self.arrays.get(r) {
                    Some(vec) => Ok(Value::Bool(vec.iter().any(|v| self.values_eq(v, &want)))),
                    None => Err(self.err(f, ip, ErrorKind::HostError, "the array reference is stale")),
                }
            }
            "insert" => return self.array_insert(r, base, f, ip),
            "remove" => return self.array_remove(r, base, f, ip),
            // `map` / `filter`（ADR-044）：元素一个个喂给脚本函数。
            //
            // 走 `run_nested`（VM 自己的重入路径，`print` 调 `fmt` 用的就是它），
            // 不是宿主回调 —— 宿主函数那条路拿 `&mut Vm` 时没法再进解释器，
            // 要做得先把 `Vm` 包进 `Rc<RefCell<_>>`，等于给每次方法调用加一层
            // 运行期借用检查。
            "map" | "filter" | "for_each" => return self.array_map_filter(r, base, who, unit, f, ip),
            // `flat_map(f)`：函数返回一个数组，结果拼成一条（ADR-086）。
            //
            // 和 `map(f).flatten()` 的区别只在中间那个嵌套数组不用真的造出来 ——
            // 但它也不是"顺手"，`split` 类的函数返回的就是数组，串起来读
            // `lines.flat_map(|l| l.split(","))` 比两步清楚。
            "flat_map" => return self.array_flat_map(r, base, unit, f, ip),
            // `reduce(init, f)`：`f(累积, 元素)`，累积值可以是任何类型，
            // 空数组直接返回 `init`（不需要"没有初值"的那个重载）。
            //
            // 为什么参数顺序是 `(init, f)` 而不是 `(f, init)`：先给初值再给函数，
            // 和 `sort(cmp)` 把函数放最后一致，读起来是"从 init 开始，按 f 折"。
            "reduce" => {
                let mut acc = self.stack[base + 1].clone();
                let fv = self.stack[base + 2].clone();
                let Some((idx, ups)) = self.callable_of(&fv) else {
                    return Err(self.err(
                        f,
                        ip,
                        ErrorKind::TypeMismatch,
                        format!(
                            "`array.reduce(init, f)` needs a function, found {}",
                            Self::value_type_name(&fv)
                        ),
                    ));
                };
                let items: Vec<Value> =
                    self.arrays.get(r).map(|v| v.to_vec()).unwrap_or_default();
                // 融合快路径（ADR-088）：`|acc, e| -> int { acc + e.hp }` 这种
                // "一条算子 + 元素上的一步"整批折完，不开帧。算子交给 `Vm::arith`，
                // 和解释器执行 `Op::Add` 同一份代码 —— 溢出照报、位置照指。
                if let Some(total) = self.fused_fold(unit, idx, &ups, &items, acc.clone())? {
                    return Ok(total);
                }
                for it in items {
                    acc = self.run_nested(unit, idx, &ups, &[acc, it])?;
                }
                Ok(acc)
            }
            // 先算出完整的新顺序再一次性写回：半途报错时原数组保持原样。
            "sort" => return self.array_sort(r, base, argc, unit, f, ip),
            // `sort_by(key)`（ADR-080）：给每个元素算一个键，再按键的自然序排。
            //
            // 和 `sort(cmp)` 的分工：`sort` 让脚本自己判两个元素的大小，
            // `sort_by` 只需要"这个元素排第几类"。**键算完、验完才动数组** ——
            // 半途报错时原数组保持原样。
            "sort_by" => return self.array_sort_by(r, base, unit, f, ip),
            _ => unreachable!("want already covers every method name"),
        }
    }

    /// 把"可调用值"拆成 `(函数下标, 捕获环境)`（ADR-082）。
    ///
    /// 内建方法（`map` / `filter` / `sort` / `sort_by`）和 `fmt` 都从栈上拿到
    /// 一个值就要跑它，而闭包和普通函数值在这里能当同一件东西用 —— 唯一的
    /// 差别是闭包多一层环境，要跟着铺进被调帧。
    fn callable_of(&self, v: &Value) -> Option<(usize, Vec<Value>)> {
        match v {
            Value::Func(FuncRef(i)) => Some((*i as usize, Vec::new())),
            Value::Closure(g) => self
                .closures
                .get(*g)
                .map(|c| (c.func as usize, c.ups.clone())),
            _ => None,
        }
    }

    /// 把值折算成排序键（`sort()` 的元素、`sort_by(key)` 的键都走这一条）。
    /// `what` 只进错误文案：调用方要说清楚"是谁的键不对"。
    fn sort_key(
        &self,
        v: &Value,
        f: &Function,
        ip: usize,
        what: &str,
    ) -> Result<SortKey, RuaError> {
        match v {
            Value::Int(i) => Ok(SortKey::I(*i)),
            Value::Float(x) => {
                // NaN 和谁都不相等，排不出确定顺序 —— 报错比随便给一个顺序好
                if x.is_nan() {
                    return Err(self.err(
                        f,
                        ip,
                        ErrorKind::TypeMismatch,
                        format!("{what} hit NaN: it is not equal to anything, so there is no defined order"),
                    ));
                }
                Ok(SortKey::F(*x))
            }
            Value::Str(_) => Ok(SortKey::S(self.host_text(v).unwrap_or("").to_string())),
            other => Err(self.err(
                f,
                ip,
                ErrorKind::TypeMismatch,
                format!(
                    "{what} cannot sort {}: it must be all numbers or all strings — for a custom order, write `array.sort(cmp)`",
                    Self::value_type_name(other)
                ),
            )),
        }
    }

    /// 键之间**不跨类混排**：数字和字符串各排各的。
    ///
    /// `[1, "a"]` 报错，而不是给出一个"先数字后字符串"之类的任意顺序 ——
    /// 那种顺序没有语义，只会把写错的数据藏起来。
    fn check_one_class(
        &self,
        keys: &[SortKey],
        f: &Function,
        ip: usize,
        what: &str,
    ) -> Result<(), RuaError> {
        let nums = keys.iter().any(|k| !matches!(k, SortKey::S(_)));
        let strs = keys.iter().any(|k| matches!(k, SortKey::S(_)));
        if nums && strs {
            return Err(self.err(
                f,
                ip,
                ErrorKind::TypeMismatch,
                format!("{what} mixes numbers and strings: it must be all numbers or all strings — for a custom order, write `array.sort(cmp)`"),
            ));
        }
        Ok(())
    }

    /// 两个键比大小。跨类在 [`Self::check_one_class`] 里已经报掉了，
    /// 走到最后那支是逻辑错误，不是数据错误。
    fn cmp_sort_key(a: &SortKey, b: &SortKey) -> std::cmp::Ordering {
        let by_num = |x: f64, y: f64| x.partial_cmp(&y).unwrap_or(std::cmp::Ordering::Equal);
        match (a, b) {
            (SortKey::I(x), SortKey::I(y)) => x.cmp(y),
            (SortKey::S(x), SortKey::S(y)) => x.cmp(y),
            (SortKey::I(x), SortKey::F(y)) => by_num(*x as f64, *y),
            (SortKey::F(x), SortKey::I(y)) => by_num(*x, *y as f64),
            (SortKey::F(x), SortKey::F(y)) => by_num(*x, *y),
            _ => std::cmp::Ordering::Equal,
        }
    }

    /// `array.sort()` 的自然序（ADR-044）。
    ///
    /// 先把每个元素折算成键，键之间才是全序 —— 检查与排序分成两步，
    /// 排序里就不需要再容错了。
    fn natural_sort(
        &self,
        items: Vec<Value>,
        f: &Function,
        ip: usize,
    ) -> Result<Vec<Value>, RuaError> {
        let mut keyed: Vec<(SortKey, Value)> = Vec::with_capacity(items.len());
        for v in items {
            let k = self.sort_key(&v, f, ip, "`array.sort()`")?;
            keyed.push((k, v));
        }
        let keys: Vec<SortKey> = keyed.iter().map(|(k, _)| k.clone()).collect();
        self.check_one_class(&keys, f, ip, "`array.sort()`")?;
        keyed.sort_by(|(a, _), (b, _)| Self::cmp_sort_key(a, b));
        Ok(keyed.into_iter().map(|(_, v)| v).collect())
    }

    /// 跑一次比较器，只取符号：脚本写 `|a, b| a - b` 也行、按 `Ord::cmp`
    /// 的约定给 `-1 / 0 / 1` 也行，VM 只关心"负 / 零 / 正"。
    fn call_cmp(
        &mut self,
        unit: &Unit,
        idx: usize,
        ups: &[Value],
        a: &Value,
        b: &Value,
        f: &Function,
        ip: usize,
    ) -> Result<i64, RuaError> {
        let got = self.run_nested(unit, idx, ups, &[a.clone(), b.clone()])?;
        match got {
            Value::Int(i) => Ok(i.signum()),
            other => Err(self.err(
                f,
                ip,
                ErrorKind::TypeMismatch,
                format!(
                    "the comparison function of `array.sort(cmp)` must return int, found {}",
                    Self::value_type_name(&other)
                ),
            )),
        }
    }

    /// 字典方法。和 [`Self::array_method`] 一样：内建类型没有 descriptor，
    /// 方法名在 VM 里查。
    #[allow(clippy::too_many_arguments)]
    fn dict_method(
        &mut self,
        frame_base: usize,
        a: usize,
        argc: usize,
        name: SymbolId,
        unit: &Unit,
        f: &Function,
        ip: usize,
    ) -> Result<Value, RuaError> {
        let base = frame_base + a + 1;
        let Value::Dict(r) = self.stack[base].clone() else {
            return Err(self.err(f, ip, ErrorKind::TypeMismatch, "dict methods need a dict"));
        };
        let who = unit.symbol(name);

        let want = match who {
            "len" | "keys" | "values" | "entries" => 0,
            "has" | "remove" | "merge" => 1,
            // `get(k, default)`：键不在就给默认值，**不插入**（ADR-080）
            "get" => 2,
            other => {
                return Err(self.err(
                    f,
                    ip,
                    ErrorKind::FieldNotFound,
                    format!(
                        "dict has no method `{other}` (available: len / has / keys / values / entries / get / remove / merge)"
                    ),
                ));
            }
        };
        if argc != want {
            return Err(self.err(
                f,
                ip,
                ErrorKind::Arity,
                format!("`dict.{who}` takes {want} argument(s), got {argc}"),
            ));
        }

        match who {
            "len" => Ok(Value::Int(
                self.dicts.get(r).map(|d| d.len()).unwrap_or(0) as i64
            )),
            // `has` 才区分"没有"和"存了 None"（§5.4）
            "has" => {
                let k = self.stack[base + 1].clone();
                let st = Strings(&self.strings);
                match self.dicts.get(r) {
                    Some(d) => Ok(Value::Bool(d.contains(&st, &k))),
                    None => Err(self.err(f, ip, ErrorKind::HostError, "the dict reference is stale")),
                }
            }
            // `remove` 返回**被删掉的值**，键不在就是 `None`。
            // 和 `has` 一样，"没有这个键"与"存了个 None"在语言层分不开 ——
            // 要区分就先 `has` 再 `remove`（同 §5.4 的口径）。
            "remove" => {
                let k = self.stack[base + 1].clone();
                let st = Strings(&self.strings);
                match self.dicts.get_mut(r) {
                    Some(d) => Ok(d.remove(&st, &k).unwrap_or(Value::None)),
                    None => Err(self.err(f, ip, ErrorKind::HostError, "the dict reference is stale")),
                }
            }
            // `get(k, default)`：键不在就给默认值，**原字典一个键都不加**。
            //
            // 为什么强制带默认值（而不是 `get(k)` 给 `T?`）：`T?` 那条路
            // 调用点还得再判一次空，"没有就取这个"本来就是一个动作。
            // 要区分"没有"和"存了 None"，用 `has`。
            "get" => {
                let k = self.stack[base + 1].clone();
                let dflt = self.stack[base + 2].clone();
                let st = Strings(&self.strings);
                match self.dicts.get(r) {
                    Some(d) => Ok(d.get(&st, &k).cloned().unwrap_or(dflt)),
                    None => Err(self.err(f, ip, ErrorKind::HostError, "the dict reference is stale")),
                }
            }
            // `keys` / `values` 按插入顺序导出成 array
            "keys" | "values" => {
                let mut items = Vec::new();
                match self.dicts.get(r) {
                    Some(d) => {
                        if who == "keys" {
                            for k in d.keys() {
                                items.push(k.clone());
                            }
                        } else {
                            for v in d.values() {
                                items.push(v.clone());
                            }
                        }
                    }
                    None => return Err(self.err(f, ip, ErrorKind::HostError, "the dict reference is stale")),
                }
                let arr = self.alloc_array(items);
                Ok(Value::Array(arr))
            }
            // `entries()`：按插入顺序导出成 `[[键, 值], …]`（ADR-086）。
            //
            // 没有元组，所以一项就是一个两元素数组。`keys` / `values` 分开取
            // 要求两边按下标对齐 —— 只要中间有一次 `remove`，那个假设就悄悄错了；
            // 成对导出把"同一项"这件事交给运行时保证。
            "entries" => {
                // 先整体拷出来再分配：`alloc_array` 要 `&mut self`，
                // 不能和 `dicts` 的不可变借用同时存在。
                let pairs: Vec<(Value, Value)> = match self.dicts.get(r) {
                    Some(d) => d.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
                    None => return Err(self.err(f, ip, ErrorKind::HostError, "the dict reference is stale")),
                };
                let mut items = Vec::with_capacity(pairs.len());
                for (k, v) in pairs {
                    let pair = self.alloc_array(vec![k, v]);
                    items.push(Value::Array(pair));
                }
                let arr = self.alloc_array(items);
                Ok(Value::Array(arr))
            }
            // `merge(other)`：**原地**把 `other` 的键写进来，同名的以 `other` 为准，
            // 返回 `None` —— 和 `push` / `sort` / `insert` 同一个约定。
            //
            // 不返回新字典：容器方法在 Rua 里一律原地改，多一个"返回新的"会让
            // 调用点永远要猜这次到底改没改。
            "merge" => {
                let other = self.stack[base + 1].clone();
                let Value::Dict(o) = other else {
                    return Err(self.err(
                        f,
                        ip,
                        ErrorKind::TypeMismatch,
                        format!(
                            "`dict.merge(other)` needs a dict, found {}",
                            Self::value_type_name(&other)
                        ),
                    ));
                };
                if o == r {
                    return Ok(Value::None); // merging with itself is a no-op, and it avoids mutating while iterating
                }
                // 先整体拷出来：`dicts` 的两份可变借用不能同时存在。
                let pairs: Vec<(Value, Value)> = match self.dicts.get(o) {
                    Some(d) => d.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
                    None => return Err(self.err(f, ip, ErrorKind::HostError, "the dict reference is stale")),
                };
                // 全部插完才算成功：中途某个键类型不合法时，原字典保持原样。
                let mut staged = match self.dicts.get(r) {
                    Some(d) => d.clone(),
                    None => return Err(self.err(f, ip, ErrorKind::HostError, "the dict reference is stale")),
                };
                let st = Strings(&self.strings);
                for (k, v) in pairs {
                    staged.insert(&st, k, v).map_err(|_| {
                        self.err(
                            f,
                            ip,
                            ErrorKind::TypeMismatch,
                            "dict keys can only be None / bool / int / string (§5.4)",
                        )
                    })?;
                }
                if let Some(slot) = self.dicts.get_mut(r) {
                    *slot = staged;
                }
                Ok(Value::None)
            }
            _ => unreachable!("want already covers every method name"),
        }
    }

    /// 值相等。语言层面没有 `==` 对对象/数组的深比较，这里也只做浅比较：
    /// 容器比引用，字符串比内容。
    fn values_eq(&self, a: &Value, b: &Value) -> bool {
        match (a, b) {
            (Value::None, Value::None) => true,
            (Value::Bool(x), Value::Bool(y)) => x == y,
            (Value::Int(x), Value::Int(y)) => x == y,
            (Value::Float(x), Value::Float(y)) => x == y,
            (Value::Str(x), Value::Str(y)) => self.strings.get(*x) == self.strings.get(*y),
            (Value::Array(x), Value::Array(y)) => x == y,
            // 列组也只比引用：`c == c` 为真，`c.to_array() == c` 不是一件事
            // （一个是列、一个是行式数组），不给它们编"内容相同"的假相等。
            (Value::Column(x), Value::Column(y)) => x == y,
            (Value::Dict(x), Value::Dict(y)) => x == y,
            (Value::Object(x), Value::Object(y)) => x == y,
            // 句柄按"是不是同一个对象"比，不按槽 —— 同一个 `Rc` 交出两次现在只占
            // 一个槽（`alloc_host` 去重），而 `new_counter()` 造的两个对象各占一个
            // 槽；比槽号两种情况都不对，`Rc::ptr_eq` 两种情况都对。`array.index_of`
            // 和 dict 键都靠这一条。
            (Value::Host(x), Value::Host(y)) => match (
                self.host_slots.get(*x),
                self.host_slots.get(*y),
            ) {
                (Some(a), Some(b)) => std::rc::Rc::ptr_eq(&a.obj, &b.obj),
                // 槽已经被 GC 收走：退回比槽号（两个都失效时才是同一个）。
                _ => x == y,
            },
            (Value::Type(x), Value::Type(y)) => x == y,
            _ => false,
        }
    }

    /// `Display` 的兜底实现：未实现 `Display` 的对象打印 `<类型名#槽号>`（§3.6）。
    ///
    /// 顶层不加引号（`print("a")` → `a`），容器里的人加引号
    /// （`print(["a"])` → `["a"]`）—— 否则 `{name: Rua}` 分不清哪个是字符串。
    fn display(&self, v: &Value) -> String {
        self.render(v, false)
    }

    fn render(&self, v: &Value, quoted: bool) -> String {
        self.render_at(v, quoted, 0)
    }

    /// `render` 带深度：自引用容器（`a.push(a)`）否则会一路递归到栈溢出。
    fn render_at(&self, v: &Value, quoted: bool, depth: u32) -> String {
        match v {
            Value::None => "None".into(),
            Value::Bool(b) => b.to_string(),
            Value::Int(i) => i.to_string(),
            Value::Float(f) => fmt_float(*f),
            Value::Str(r) => {
                let s = self
                    .strings
                    .get(*r)
                    .map(|s| s.to_string())
                    .unwrap_or_default();
                if quoted { format!("\"{s}\"") } else { s }
            }
            Value::Array(r) => match self.arrays.get(*r) {
                Some(items) if depth >= CONTAINER_MAX_DEPTH => {
                    format!("[… {} items]", items.len())
                }
                Some(items) => {
                    let inner: Vec<String> = items
                        .iter()
                        .map(|i| self.render_at(i, true, depth + 1))
                        .collect();
                    format!("[{}]", inner.join(", "))
                }
                None => "<array?>".into(),
            },
            Value::Func(FuncRef(i)) => format!("<fn#{i}>"),
            Value::Type(t) => format!("<type#{}>", t.0),
            Value::Object(r) => match self.objects.get(*r) {
                Some(o) => {
                    // 显示短名：`geo::a::Point` → `Point`（限定名只用于身份比较）
                    let short = o.name.rsplit("::").next().unwrap_or(o.name);
                    format!("<{short}#{}>", r.index())
                }
                None => "<object?>".into(),
            },
            // 句柄和对象长得一样（`<File#3>`）：脚本侧看它就是一个引用。
            Value::Host(r) => match self.host_slots.get(*r) {
                Some(h) => {
                    let short = h.name.rsplit("::").next().unwrap_or(h.name);
                    format!("<{short}#{}>", r.index())
                }
                None => "<handle?>".into(),
            },
            // 打印按插入顺序：`{"a": 1, "b": 2}`。删过的空洞自然被跳过。
            Value::Dict(r) => match self.dicts.get(*r) {
                Some(d) if depth >= CONTAINER_MAX_DEPTH => {
                    format!("{{… {} items}}", d.len())
                }
                Some(d) => {
                    let inner: Vec<String> = d
                        .iter()
                        .map(|(k, v)| {
                            format!(
                                "{}: {}",
                                self.render_at(k, true, depth + 1),
                                self.render_at(v, true, depth + 1)
                            )
                        })
                        .collect();
                    format!("{{{}}}", inner.join(", "))
                }
                None => "<dict?>".into(),
            },
            Value::Future(r) => {
                format!("<{:?}#{}>", v.kind(), r.index())
            }
            // 连续缓冲：显示长度就够，脚本不该靠打印看内容。
            Value::Bytes(r) => match self.host_slots.get(*r) {
                Some(_) => format!("<buffer#{}>", r.index()),
                None => "<buffer?>".into(),
            },
            // 闭包和普通函数值同一个写法：脚本层分不出这两者，也不该分得出。
            Value::Closure(r) => match self.closures.get(*r) {
                Some(c) => format!("<fn#{}>", c.func),
                None => "<fn?>".into(),
            },
            // 列组：`<column P #3, 200000 行>`。行数比内容有用 —— 20 万行铺开
            // 打印出来没人看，而"这个列组多长"是排查时第一个要问的。
            Value::Column(r) => match self.columns.get(*r) {
                Some(c) => {
                    let short = c.name.rsplit("::").next().unwrap_or(c.name);
                    format!("<column {short} #{}: {} 行>", r.index(), c.rows())
                }
                None => "<column?>".into(),
            },
        }
    }
}

/// 把 `strings` 借给 `Dict` 做键比较。
///
/// 单独抽出来是为了让 `dicts.get_mut(..)` 与它同时存在 —— 两个不同字段，
/// 借用检查器能分开算；直接传 `&self` 就不行了。
struct Strings<'a>(&'a Arena<String>);

impl rua_core::dict::StrStore for Strings<'_> {
    fn str_at(&self, r: GcRef) -> &str {
        self.0.get(r).map(|s| s.as_ref()).unwrap_or("")
    }
}

/// 浮点显示：整数形态不加 `.0`（`print(2.0)` → `2`），与 Rune 一致。
/// 十进制整数写进已有缓冲，不分配。
///
/// `i64::MIN` 的绝对值溢出，所以走 `unsigned_abs`（得到 `u64`），
/// 符号单独补。比 `write!(out, "{}", i)` 少一层 `core::fmt` 的动态分派。
fn push_i64(out: &mut String, v: i64) {
    let mut buf = [0u8; 20];
    let neg = v < 0;
    let mut u = v.unsigned_abs();
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (u % 10) as u8;
        u /= 10;
        if u == 0 {
            break;
        }
    }
    if neg {
        i -= 1;
        buf[i] = b'-';
    }
    // 只含 ASCII 数字与 '-'，UTF-8 必然合法
    out.push_str(std::str::from_utf8(&buf[i..]).expect("ASCII digits"));
}

/// 浮点的显示口径：整数值得打成 `3` 而不是 `3.0`，其余按 `{}`。
///
/// `print` / 插值 / `float.to_string()` 三处必须是同一套 —— 所以它是 `pub` 的，
/// `rua-std` 挂 `to_string` 方法时直接调这里，而不是自己再写一份格式。
pub fn fmt_float(f: f64) -> String {
    if f.is_finite() && f.fract() == 0.0 && f.abs() < 1e16 {
        format!("{}", f as i64)
    } else {
        format!("{f}")
    }
}

/// 算术运算符的中缀符号，只用于溢出报错文案。
///
/// 报错里写 `9223372036854775807 Add 1` 不如写 `+` 直观：用户写的是符号，
/// 不是助记符。
fn arith_symbol(op: Op) -> &'static str {
    match op {
        Op::Add => "+",
        Op::Sub => "-",
        Op::Mul => "*",
        Op::Div => "/",
        Op::Rem => "%",
        Op::BitAnd => "&",
        Op::BitOr => "|",
        Op::BitXor => "^",
        Op::Shl => "<<",
        Op::Shr => ">>",
        _ => "?",
    }
}

// ---------------------------------------------------------------------------
// 容器 / 对象 / 字符串指令的落地
//
// 解释器与 JIT/AOT 的 helper **共用同一份**：helper 只是把这些方法包一层
// `extern "C"` 门。指令级语义只有这里一份，编与不编不会分叉（ADR-046）。
//
// 抽出来的只有"冷"指令：数值算术、跳转、移动仍在解释器主循环里就地写，
// 那些每挪一行都可能动到分派热区的布局。
// ---------------------------------------------------------------------------
impl Vm {
    fn op_new_array(&mut self, a: usize, cap: usize) {
        let r = self.alloc_array(Vec::with_capacity(cap));
        self.stack[a] = Value::Array(r);
    }

    fn op_array_push(
        &mut self,
        a: usize,
        b: usize,
        f: &Function,
        ip: usize,
    ) -> Result<(), RuaError> {
        let arr = self.stack[a].clone();
        let v = self.stack[b].clone();
        let Value::Array(r) = arr else {
            return Err(self.err(f, ip, ErrorKind::TypeMismatch, "indexing needs an array"));
        };
        match self.arrays.get_mut(r) {
            Some(vec) => vec.push(v),
            None => {
                return Err(self.err(f, ip, ErrorKind::HostError, "the array reference is stale"));
            }
        }
        Ok(())
    }

    fn op_array_len(
        &mut self,
        a: usize,
        b: usize,
        f: &Function,
        ip: usize,
    ) -> Result<(), RuaError> {
        let n = match self.stack[b] {
            Value::Array(r) => self.arrays.get(r).map(|v| v.len()).unwrap_or(0),
            // 列组：行数就是列长。`c.len()` 与 `c.to_array().len()` 必须一致。
            Value::Column(r) => self.columns.get(r).map(|c| c.rows()).unwrap_or(0),
            _ => {
                return Err(self.err(f, ip, ErrorKind::TypeMismatch, "`len` needs an array"));
            }
        };
        self.stack[a] = Value::Int(n as i64);
        Ok(())
    }

    fn op_array_get(
        &mut self,
        a: usize,
        b: usize,
        c: usize,
        f: &Function,
        ip: usize,
    ) -> Result<(), RuaError> {
        let container = self.stack[b].clone();
        let idx = self.stack[c].clone();
        match container {
            // 连续缓冲：直接下标，不装箱成 `Value`。这是 `bytes` 存在的全部理由 ——
            // 一列 1000 个 f64 从"16 字节 tagged 拷贝"变成"8 字节直读"。
            Value::Bytes(r) => {
                let Value::Int(i) = idx else {
                    return Err(self.err(f, ip, ErrorKind::TypeMismatch, "the buffer index must be int"));
                };
                let Some(slot) = self.host_slots.get(r) else {
                    return Err(self.err(f, ip, ErrorKind::HostError, "the buffer reference is stale"));
                };
                let Some(buf) = slot.obj.downcast_ref::<RefCell<Vec<f64>>>() else {
                    return Err(self.err(f, ip, ErrorKind::HostError, "the buffer payload has the wrong type"));
                };
                let buf = buf.borrow();
                if i < 0 || i as usize >= buf.len() {
                    return Err(self.err(
                        f,
                        ip,
                        ErrorKind::IndexOutOfBounds,
                        format!("index {i} is out of bounds (length {})", buf.len()),
                    ));
                }
                self.stack[a] = Value::Float(buf[i as usize]);
            }
            Value::Array(r) => {
                let Value::Int(i) = idx else {
                    return Err(self.err(f, ip, ErrorKind::TypeMismatch, "the array index must be int"));
                };
                let Some(vec) = self.arrays.get(r) else {
                    return Err(self.err(f, ip, ErrorKind::HostError, "the array reference is stale"));
                };
                if i < 0 || i as usize >= vec.len() {
                    return Err(self.err(
                        f,
                        ip,
                        ErrorKind::IndexOutOfBounds,
                        format!("index {i} is out of bounds (length {})", vec.len()),
                    ));
                }
                self.stack[a] = vec[i as usize].clone();
            }
            Value::Dict(r) => {
                let st = Strings(&self.strings);
                let got = match self.dicts.get(r) {
                    Some(d) => d.get(&st, &idx).cloned(),
                    None => {
                        return Err(self.err(f, ip, ErrorKind::HostError, "the dict reference is stale"));
                    }
                };
                self.stack[a] = got.unwrap_or(Value::None);
            }
            // 列组（ADR-090）：按下标取一行，**拼一个新对象**出来 —— 列里没有
            // "某一行的对象"可以给引用，所以这里明确是拷贝。
            Value::Column(r) => {
                let Value::Int(i) = idx else {
                    return Err(self.err(f, ip, ErrorKind::TypeMismatch, "the column index must be int"));
                };
                self.stack[a] = self.column_row(r, i, f, ip)?;
            }
            _ => {
                return Err(self.err(f, ip, ErrorKind::TypeMismatch, "indexing needs an array or a dict"));
            }
        }
        Ok(())
    }

    fn op_array_set(
        &mut self,
        a: usize,
        b: usize,
        c: usize,
        f: &Function,
        ip: usize,
    ) -> Result<(), RuaError> {
        let container = self.stack[a].clone();
        let idx = self.stack[b].clone();
        let v = self.stack[c].clone();
        match container {
            // 连续缓冲写入：`f64` 直接落进 `Vec<f64>`，不产生 `Value`。
            Value::Bytes(r) => {
                let Value::Int(i) = idx else {
                    return Err(self.err(f, ip, ErrorKind::TypeMismatch, "the buffer index must be int"));
                };
                let Some(slot) = self.host_slots.get(r) else {
                    return Err(self.err(f, ip, ErrorKind::HostError, "the buffer reference is stale"));
                };
                let Some(buf) = slot.obj.downcast_ref::<RefCell<Vec<f64>>>() else {
                    return Err(self.err(f, ip, ErrorKind::HostError, "the buffer payload has the wrong type"));
                };
                let mut buf = buf.borrow_mut();
                if i < 0 || i as usize >= buf.len() {
                    return Err(self.err(
                        f,
                        ip,
                        ErrorKind::IndexOutOfBounds,
                        format!("index {i} is out of bounds (length {})", buf.len()),
                    ));
                }
                buf[i as usize] = match v {
                    Value::Float(x) => x,
                    Value::Int(x) => x as f64,
                    _ => {
                        return Err(self.err(
                            f,
                            ip,
                            ErrorKind::TypeMismatch,
                            "a buffer can only hold floats",
                        ));
                    }
                };
            }
            Value::Array(r) => {
                let Value::Int(i) = idx else {
                    return Err(self.err(f, ip, ErrorKind::TypeMismatch, "the array index must be int"));
                };
                let len = self.arrays.get(r).map(|v| v.len()).unwrap_or(0);
                if i < 0 || i as usize >= len {
                    return Err(self.err(
                        f,
                        ip,
                        ErrorKind::IndexOutOfBounds,
                        format!("index {i} is out of bounds (length {len})"),
                    ));
                }
                if let Some(vec) = self.arrays.get_mut(r) {
                    vec[i as usize] = v;
                }
            }
            Value::Dict(r) => {
                let res = {
                    let st = Strings(&self.strings);
                    self.dicts.get_mut(r).map(|d| d.insert(&st, idx, v))
                };
                match res {
                    None => {
                        return Err(self.err(f, ip, ErrorKind::HostError, "the dict reference is stale"));
                    }
                    Some(Ok(_)) => {}
                    Some(Err(_)) => {
                        return Err(self.err(
                            f,
                            ip,
                            ErrorKind::TypeMismatch,
                            "dict keys can only be None / bool / int / string (§5.4)",
                        ));
                    }
                }
            }
            // 列组（ADR-090）：写一行 = 把这份对象的字段拆进各列。类型必须一致，
            // 否则就是往列里塞它装不下的东西。
            Value::Column(r) => {
                let Value::Int(i) = idx else {
                    return Err(self.err(f, ip, ErrorKind::TypeMismatch, "the column index must be int"));
                };
                self.column_set_row(r, i, v, f, ip)?;
            }
            _ => {
                return Err(self.err(f, ip, ErrorKind::TypeMismatch, "index assignment needs an array or a dict"));
            }
        }
        Ok(())
    }

    fn op_new_dict(&mut self, a: usize, cap: usize) {
        let r = self.alloc_dict(Dict::with_capacity(cap));
        self.stack[a] = Value::Dict(r);
    }

    fn op_dict_len(&mut self, a: usize, b: usize, f: &Function, ip: usize) -> Result<(), RuaError> {
        let n = match self.stack[b] {
            Value::Dict(r) => self.dicts.get(r).map(|d| d.len()).unwrap_or(0),
            _ => {
                return Err(self.err(f, ip, ErrorKind::TypeMismatch, "`len` needs a dict"));
            }
        };
        self.stack[a] = Value::Int(n as i64);
        Ok(())
    }

    fn op_dict_get(
        &mut self,
        a: usize,
        b: usize,
        c: usize,
        f: &Function,
        ip: usize,
    ) -> Result<(), RuaError> {
        let d = self.stack[b].clone();
        let k = self.stack[c].clone();
        let Value::Dict(r) = d else {
            return Err(self.err(f, ip, ErrorKind::TypeMismatch, "indexing needs a dict"));
        };
        let st = Strings(&self.strings);
        let got = match self.dicts.get(r) {
            Some(dict) => dict.get(&st, &k).cloned(),
            None => {
                return Err(self.err(f, ip, ErrorKind::HostError, "the dict reference is stale"));
            }
        };
        // 缺键读返回 `None`，不报错（§5.4）。
        self.stack[a] = got.unwrap_or(Value::None);
        Ok(())
    }

    fn op_dict_set(
        &mut self,
        a: usize,
        b: usize,
        c: usize,
        f: &Function,
        ip: usize,
    ) -> Result<(), RuaError> {
        let d = self.stack[a].clone();
        let k = self.stack[b].clone();
        let v = self.stack[c].clone();
        let Value::Dict(r) = d else {
            return Err(self.err(f, ip, ErrorKind::TypeMismatch, "index assignment needs a dict"));
        };
        let res = {
            let st = Strings(&self.strings);
            self.dicts
                .get_mut(r)
                .map(|dict| dict.insert(&st, k, v))
        };
        match res {
            None => {
                return Err(self.err(f, ip, ErrorKind::HostError, "the dict reference is stale"));
            }
            Some(Ok(_)) => {}
            Some(Err(_)) => {
                return Err(self.err(
                    f,
                    ip,
                    ErrorKind::TypeMismatch,
                    "dict keys can only be None / bool / int / string (§5.4)",
                ));
            }
        }
        Ok(())
    }

    fn op_dict_entry(
        &mut self,
        a: usize,
        b: usize,
        c: usize,
        aux: u32,
        f: &Function,
        ip: usize,
    ) -> Result<(), RuaError> {
        let d = self.stack[b].clone();
        let Value::Dict(r) = d else {
            return Err(self.err(f, ip, ErrorKind::TypeMismatch, "key-value iteration needs a dict"));
        };
        let idx = match self.stack[c] {
            Value::Int(n) if n >= 0 => n as usize,
            ref other => {
                return Err(self.err(
                    f,
                    ip,
                    ErrorKind::TypeMismatch,
                    format!("the key-value iteration index must be a non-negative int, found {:?}", other.kind()),
                ));
            }
        };
        let picked = match self.dicts.get(r) {
            Some(dict) => match dict.nth(idx) {
                Some((k, v)) => Some(if aux == 0 { k.clone() } else { v.clone() }),
                None => {
                    return Err(self.err(
                        f,
                        ip,
                        ErrorKind::IndexOutOfBounds,
                        format!("dict key-value iteration index {idx} is out of bounds (compiler bug)"),
                    ));
                }
            },
            None => {
                return Err(self.err(f, ip, ErrorKind::HostError, "the dict reference is stale"));
            }
        };
        self.stack[a] = picked.expect("the two branches above already cover it");
        Ok(())
    }

    fn op_new_object(
        &mut self,
        unit: &Unit,
        a: usize,
        type_idx: u32,
        f: &Function,
        ip: usize,
    ) -> Result<(), RuaError> {
        let Some(desc) = unit.type_at(type_idx) else {
            return Err(self.err(
                f,
                ip,
                ErrorKind::HostError,
                "the type index is not in the type table (unit and bytecode disagree)",
            ));
        };
        let obj = Object {
            desc,
            name: unit.symbol(desc.name),
            fields: vec![Value::None; desc.fields.len()].into(),
        };
        let r = self.alloc_object(obj);
        self.stack[a] = Value::Object(r);
        Ok(())
    }

    /// `let c: column<P> = []`：按标注给定的 descriptor 建一组空列。
    ///
    /// 空列没有行，所以形状不可能从值里看出来 —— 这一条的形状来自编译期。
    /// 之后 `push` 的类型校验照常：它的依据是列组自己的 `desc`，与这里无关。
    fn op_new_column(
        &mut self,
        unit: &Unit,
        a: usize,
        type_idx: u32,
        f: &Function,
        ip: usize,
    ) -> Result<(), RuaError> {
        let Some(desc) = unit.type_at(type_idx) else {
            return Err(self.err(
                f,
                ip,
                ErrorKind::HostError,
                "the type index is not in the type table (unit and bytecode disagree)",
            ));
        };
        let cols = vec![Vec::new(); desc.fields.len()];
        let col = column::Column {
            desc,
            name: unit.symbol(desc.name),
            cols,
        };
        self.stack[a] = Value::Column(self.alloc_column(col));
        Ok(())
    }

    fn op_init_field(
        &mut self,
        unit: &Unit,
        a: usize,
        b: usize,
        sym: u32,
        f: &Function,
        ip: usize,
    ) -> Result<(), RuaError> {
        let value = self.stack[b].clone();
        let Value::Object(r) = self.stack[a].clone() else {
            return Err(self.err(f, ip, ErrorKind::TypeMismatch, "literal construction needs an object"));
        };
        let sym = SymbolId(sym);
        let Some(obj) = self.objects.get_mut(r) else {
            return Err(self.err(f, ip, ErrorKind::HostError, "the object reference is stale"));
        };
        match obj.desc.fields.iter().position(|x| x.name == sym) {
            Some(i) => obj.fields[i] = value,
            None => {
                let owner = obj.name;
                return Err(self.err(
                    f,
                    ip,
                    ErrorKind::FieldNotFound,
                    format!("`{owner}` has no field `{}`", unit.symbol(sym)),
                ));
            }
        }
        Ok(())
    }

    fn op_get_field(
        &mut self,
        unit: &Unit,
        a: usize,
        b: usize,
        sym: u32,
        f: &Function,
        ip: usize,
    ) -> Result<(), RuaError> {
        let Value::Object(r) = self.stack[b].clone() else {
            return Err(self.err(f, ip, ErrorKind::TypeMismatch, "field access needs an object"));
        };
        let sym = SymbolId(sym);
        let Some(obj) = self.objects.get(r) else {
            return Err(self.err(f, ip, ErrorKind::HostError, "the object reference is stale"));
        };
        match obj.desc.fields.iter().position(|x| x.name == sym) {
            Some(i) => {
                let v = obj.fields[i].clone();
                self.stack[a] = v;
            }
            None => {
                let owner = obj.name;
                return Err(self.err(
                    f,
                    ip,
                    ErrorKind::FieldNotFound,
                    format!("`{owner}` has no field `{}`", unit.symbol(sym)),
                ));
            }
        }
        Ok(())
    }

    /// `LoadField`：按静态下标取字段。
    ///
    /// 比 `op_get_field` 少的就是那个 `position` 扫描 —— 编译期已经把
    /// `(类型, 字段名)` 折成 `(desc 下标, 字段下标)`。
    ///
    /// **省下的量随字段数走**（`bench/README.md`「2026-12-08 字段读」实测，
    /// 8 字段结构体读最后两个、2000 万次）：解释器侧每次约 4.8 ns，AOT 侧
    /// 约 2.6 ns。名字扫描的代价就是字段数 —— 2 字段时只有不到 1 ns。
    /// 对象表示没动（还是 `Vec<Value>`），所以 arena 查表那一份成本还在。
    ///
    /// 校验还是留着：`obj.desc` 必须是 `unit.types[ti]` 那一份。静态类型已经
    /// 保证这一点（同一个 `Ty::Named` 只映射到一个 `ti`），但"保证"和"检查"
    /// 差的是**错了会不会静默**——下标错位读到的是别人的字段，那种值不会崩，
    /// 只会在很远的地方算错，最难查。
    fn op_load_field(
        &mut self,
        unit: &Unit,
        a: usize,
        b: usize,
        index: usize,
        ti: u32,
        f: &Function,
        ip: usize,
    ) -> Result<(), RuaError> {
        let Value::Object(r) = self.stack[b].clone() else {
            return Err(self.err(f, ip, ErrorKind::TypeMismatch, "field access needs an object"));
        };
        let Some(obj) = self.objects.get(r) else {
            return Err(self.err(f, ip, ErrorKind::HostError, "the object reference is stale"));
        };
        let Some(desc) = unit.types.get(ti as usize) else {
            return Err(self.err(
                f,
                ip,
                ErrorKind::HostError,
                format!("`LoadField` type index {ti} is beyond the type table"),
            ));
        };
        if !std::ptr::eq(obj.desc, *desc) {
            return Err(self.err(
                f,
                ip,
                ErrorKind::HostError,
                format!(
                    "`LoadField` type mismatch: compiled as `{}`, but this value is `{}`",
                    unit.symbol(desc.name),
                    obj.name
                ),
            ));
        }
        let Some(v) = obj.fields.get(index) else {
            return Err(self.err(
                f,
                ip,
                ErrorKind::HostError,
                format!(
                    "`LoadField` field index {index} is beyond `{}` (which has {} fields)",
                    obj.name,
                    obj.fields.len()
                ),
            ));
        };
        let v = v.clone();
        self.stack[a] = v;
        Ok(())
    }

    /// `StoreField`：按静态下标写字段。
    ///
    /// 和 `op_load_field` 同一套校验，但**理由比它重**：读错字段只是拿到错的值，
    /// 写错字段会改坏别人的数据 —— 那种破坏在很远的地方才显形。所以
    /// `obj.desc` 与 `unit.types[ti]` 的指针校验在这里是必需项，不是保险。
    fn op_store_field(
        &mut self,
        unit: &Unit,
        a: usize,
        b: usize,
        index: usize,
        ti: u32,
        f: &Function,
        ip: usize,
    ) -> Result<(), RuaError> {
        let Value::Object(r) = self.stack[a].clone() else {
            return Err(self.err(f, ip, ErrorKind::TypeMismatch, "field assignment needs an object"));
        };
        let value = self.stack[b].clone();
        let Some(desc) = unit.types.get(ti as usize) else {
            return Err(self.err(
                f,
                ip,
                ErrorKind::HostError,
                format!("`StoreField` type index {ti} is beyond the type table"),
            ));
        };
        let Some(obj) = self.objects.get_mut(r) else {
            return Err(self.err(f, ip, ErrorKind::HostError, "the object reference is stale"));
        };
        if !std::ptr::eq(obj.desc, *desc) {
            let compile = unit.symbol(desc.name);
            let actual = obj.name;
            return Err(self.err(
                f,
                ip,
                ErrorKind::HostError,
                format!("`StoreField` type mismatch: compiled as `{compile}`, but this value is `{actual}`"),
            ));
        }
        let n = obj.fields.len();
        if index >= n {
            let owner = obj.name;
            return Err(self.err(
                f,
                ip,
                ErrorKind::HostError,
                format!("`StoreField` field index {index} is beyond `{owner}` (which has {n} fields)"),
            ));
        }
        obj.fields[index] = value;
        Ok(())
    }

    fn op_set_field(
        &mut self,
        unit: &Unit,
        a: usize,
        b: usize,
        sym: u32,
        f: &Function,
        ip: usize,
    ) -> Result<(), RuaError> {
        let Value::Object(r) = self.stack[a].clone() else {
            return Err(self.err(f, ip, ErrorKind::TypeMismatch, "field assignment needs an object"));
        };
        let value = self.stack[b].clone();
        let sym = SymbolId(sym);
        let Some(obj) = self.objects.get_mut(r) else {
            return Err(self.err(f, ip, ErrorKind::HostError, "the object reference is stale"));
        };
        match obj.desc.fields.iter().position(|x| x.name == sym) {
            Some(i) => obj.fields[i] = value,
            None => {
                let owner = obj.name;
                return Err(self.err(
                    f,
                    ip,
                    ErrorKind::FieldNotFound,
                    format!("`{owner}` has no field `{}`", unit.symbol(sym)),
                ));
            }
        }
        Ok(())
    }

    fn op_to_string(&mut self, unit: &Unit, a: usize, b: usize) {
        let v = self.stack[b].clone();
        let text = self.display_fmt(unit, &v);
        let r = self.alloc_owned(text);
        self.stack[a] = Value::Str(r);
    }

    fn op_check_not_none(&self, a: usize, f: &Function, ip: usize) -> Result<(), RuaError> {
        if matches!(self.stack[a], Value::None) {
            return Err(self.null_access(f, ip));
        }
        Ok(())
    }

    fn op_panic(&self, a: usize, f: &Function, ip: usize) -> RuaError {
        let msg = self.panic_message(a);
        self.err(f, ip, ErrorKind::UserError, msg)
    }

    /// 内建接收者上的方法调用（array / dict / string / int / float）。
    ///
    /// `None` 表示接收者不是这几种，交给 [`Vm::resolve_method`] 走对象路径 ——
    /// 那一条要真的开帧，只有解释器主循环和 helper 各自去接。
    #[allow(clippy::too_many_arguments)]
    fn method_fast(
        &mut self,
        unit: &Unit,
        frame_base: usize,
        a: usize,
        argc: usize,
        name: SymbolId,
        f: &Function,
        ip: usize,
    ) -> Option<Result<Value, RuaError>> {
        // `a` 是**绝对**槽号（`self.stack` 的下标）；`*_method` 那一族要的是
        // 相对槽号 —— 它们自己会加 `frame_base`。两种约定在同一段代码里碰面，
        // 这里显式换一次，别让调用方猜。
        let recv = a + 1;
        let rel = a - frame_base;
        if matches!(self.stack[recv], Value::Array(_)) {
            let hooked = self.method_entry("array", unit.symbol(name)).is_some();
            return Some(if hooked {
                self.builtin_type_method("array", frame_base, rel, argc - 1, name, unit, f, ip)
            } else {
                self.array_method(frame_base, rel, argc - 1, name, unit, f, ip)
            });
        }
        if matches!(self.stack[recv], Value::Dict(_)) {
            return Some(self.dict_method(frame_base, rel, argc - 1, name, unit, f, ip));
        }
        // 列组（ADR-090）：方法在 VM 里（`column_method`），不进宿主方法表 ——
        // 和 `array` 同一个位置、同一个理由。
        if matches!(self.stack[recv], Value::Column(_)) {
            return Some(self.column_method(frame_base, rel, argc - 1, name, unit, f, ip));
        }
        if matches!(self.stack[recv], Value::Str(_)) {
            return Some(self.builtin_type_method(
                "string",
                frame_base,
                rel,
                argc - 1,
                name,
                unit,
                f,
                ip,
            ));
        }
        if let Value::Int(_) | Value::Float(_) = self.stack[recv] {            let ty = match self.stack[recv] {
                Value::Int(_) => "int",
                _ => "float",
            };
            return Some(self.builtin_type_method(
                ty,
                frame_base,
                rel,
                argc - 1,
                name,
                unit,
                f,
                ip,
            ));
        }
        None
    }

    /// 一个值当方法接收者时，它的**类型标识** —— 宿主方法表（`type_methods`）按它查。
    ///
    /// 这一条是"哪些类型有宿主方法、查哪张表"的**唯一**答案，`method_host_on_object`
    /// 和融合（`fused_applicable`）都调它。以前这段判断在对象分支和句柄分支各写了一遍，
    /// 于是融合只认得句柄 —— 值投影和字符串明明走的是同一张表，却接不上。
    ///
    /// 返回 `None`：这个值没有宿主方法表可查（数组/字典的方法在 VM 里，不在表里）。
    fn receiver_type_name(&self, unit: &Unit, v: &Value) -> Option<&'static str> {
        match v {
            // 句柄：对象在宿主那边，没有 descriptor —— 类型名就在槽里
            // （`#[rua::handle]` 生成的 `RuaHandle::NAME`）。
            Value::Host(r) => Some(self.host_slots.get(*r)?.name),
            // 值投影：类型名在 descriptor 里，可能带模块前缀（`main::Vec2`），
            // 而注册用的是清单里的名字 —— 两个都试。
            Value::Object(r) => {
                let full = unit.symbol(self.objects.get(*r)?.desc.name);
                let short = full.rsplit("::").next().unwrap_or(full);
                if self.type_methods.contains_key(full) {
                    Some(full)
                } else if self.type_methods.contains_key(short) {
                    Some(short)
                } else {
                    None
                }
            }
            // 内建标量/字符串：`"a,b".split(",")`、`(-3).abs()` 这些也是宿主方法。
            Value::Str(_) => Some("string"),
            Value::Int(_) => Some("int"),
            Value::Float(_) => Some("float"),
            _ => None,
        }
    }

    /// 宿主挂在**具名类型**上的方法（`#[rua::impls]` 生成的 `register_type_method`）。
    ///
    /// descriptor 里没有这份 —— 它是宿主的，脚本源码看不见。只做兜底：
    /// 脚本自己的 `impl` 优先，找不到才往这里走。
    fn method_host_on_object(
        &mut self,
        frame_base: usize,
        a: usize,
        argc: usize,
        name: SymbolId,
        unit: &Unit,
        f: &Function,
        ip: usize,
    ) -> Option<Result<Value, RuaError>> {
        let recv = a + 1;
        // 实际只会有句柄和值投影走到这里：内建接收者在 `method_fast` 就返回了。
        let ty = self.receiver_type_name(unit, &self.stack[recv])?;
        let hooked = self.method_entry(ty, unit.symbol(name)).is_some();
        if !hooked {
            return None;
        }
        let rel = a - frame_base;
        Some(self.builtin_type_method(ty, frame_base, rel, argc - 1, name, unit, f, ip))
    }

    /// 对象方法的目标函数下标。找不到 / 参数个数不对就抛。
    fn resolve_method(
        &self,
        unit: &Unit,
        a: usize,
        argc: usize,
        name: SymbolId,
        f: &Function,
        ip: usize,
    ) -> Result<usize, RuaError> {
        let recv = a + 1;
        let Value::Object(r) = self.stack[recv].clone() else {
            return Err(self.err(
                f,
                ip,
                ErrorKind::TypeMismatch,
                format!(
                    "`{}` cannot be called on `{}`: dynamic dispatch only works on struct instances",
                    unit.symbol(name),
                    format!("{:?}", self.stack[recv].kind()).to_lowercase()
                ),
            ));
        };
        let Some(obj) = self.objects.get(r) else {
            return Err(self.err(f, ip, ErrorKind::HostError, "the object reference is stale"));
        };
        let (owner, target) = (obj.name, obj.desc);
        let found = target.methods.iter().find(|m| m.name == name && m.has_self);
        let Some(md) = found else {
            return Err(self.err(
                f,
                ip,
                ErrorKind::FieldNotFound,
                format!("`{owner}` has no method `{}`", unit.symbol(name)),
            ));
        };
        let idx = md.func.0;
        let Some(callee) = unit.functions.get(idx as usize) else {
            return Err(self.err(f, ip, ErrorKind::Arity, "the method target is not in the function table"));
        };
        if argc != callee.params as usize {
            return Err(self.err(
                f,
                ip,
                ErrorKind::Arity,
                format!(
                    "`{}::{}(..)` takes {argc} argument(s), got {}",
                    owner, callee.name, callee.params
                ),
            ));
        }
        Ok(idx as usize)
    }
}

impl Default for Vm {
    fn default() -> Self {
        Self::new()
    }
}

/// `Kind` 只在这里被用到一次，保住"值的分类是约定"这条。
#[allow(dead_code)]
fn _kind_is_used(k: Kind) -> u8 {
    k as u8
}
/// 排序键（ADR-044 / ADR-080）：数字按值比，字符串按字典序比。
///
/// `int` 与 `float` 放在同一个数值序里（`1 < 1.5`），所以是三个变体而不是
/// 按 `Value` 直接比 —— 键之间必须有全序，这是排序的前提。
#[derive(Clone)]
enum SortKey {
    I(i64),
    F(f64),
    S(String),
}



