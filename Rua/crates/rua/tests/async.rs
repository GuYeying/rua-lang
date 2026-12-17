//! `async` / `await`：真协程（ADR-067 B3）。
//!
//! 守四件事，每一条都是"看起来对、其实语义分叉"的位置：
//!
//! 1. **惰性**：调 `async fn` 只建协程，函数体一行都不跑 —— 用"体里除零"
//!    来证：不 `await` 就绝不报错。
//! 2. **`await` 取值**：`await` 拿到的是 `Future<T>` 里面的 `T`，不是句柄本身。
//! 3. **嵌套**：`async fn` 里 `await` 另一个 `async fn`，驱动是递归的。
//! 4. **幂等**：同一个句柄 `await` 两次拿同一个值，不重跑、不报"任务还没结束"。
//!
//! 整份文件靠 `std.time` 的定时器（`await sleep`）和 `std.thread` 的池线程推进，
//! 两者都是 feature。关掉之后这些用例没有可跑的东西 —— 不是"失败了"，是
//! "这个构建里不存在"，所以按 crate 门控而不是逐条 `#[cfg]`。
#![cfg(all(feature = "std-time", feature = "thread"))]

use std::sync::Arc;

use rua::core::MemoryLoader;
use rua::{Compiler, Op, Value, Vm};

fn unit_of(src: &str) -> Arc<rua::Unit> {
    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = rua::ExternalSymbols::default();
    rua::std::declare(&mut ext);
    let graph = rua::load_module_graph_with("main", &loader, &ext);
    let errors: Vec<String> = graph
        .modules
        .iter()
        .flat_map(|m| m.diagnostics.iter().map(|d| d.message.clone()))
        .collect();
    assert!(errors.is_empty(), "the analysis pass already failed: {errors:?}");
    let mut cc = Compiler::new(Box::new(loader));
    for h in rua::std::hosts() {
        cc = cc.with_host(h.name, h.params.len());
    }
    cc.compile_graph(&graph).expect("compilation failed")
}

fn vm_for(unit: &Arc<rua::Unit>) -> Vm {
    let mut vm = Vm::new();
    rua::std::install(&mut vm);
    vm.attach_unit(Arc::clone(unit));
    vm
}

/// 跑一个函数；入口是 `async fn` 时它会返回 `Future`，再 `await` 一次拆包。
fn call(vm: &mut Vm, unit: &rua::Unit, name: &str, args: Vec<Value>) -> Result<Value, rua::RuaError> {
    let idx = Vm::find(unit, name).unwrap_or_else(|| panic!("cannot find {name}"));
    let out = vm.run(unit, idx, args)?;
    match &out {
        Value::Future(_) => vm.await_value(&out),
        _ => Ok(out),
    }
}

fn int_of(v: &Value) -> i64 {
    match v {
        Value::Int(i) => *i,
        other => panic!("expected int, got {other:?}"),
    }
}

/// 1. 惰性：`async fn` 不 `await` 就不跑体。
///
/// `boom` 的体里第一句就是整数除零 —— 一跑必报错。这里调它、把句柄丢掉、
/// 再返回一个正常值：只要能正常返回，就说明函数体确实没执行。反过来如果哪天
/// 有人把 `CallAsync` 退化成"调用即执行"，这条会立刻炸在除零上。
#[test]
fn async_fn_is_lazy() {
    let src = r#"
async fn boom() -> int {
    let a: int = 1 / 0;
    return a;
}

fn main() -> int {
    let h = boom();
    return 42;
}
"#;
    let unit = unit_of(src);
    let mut vm = vm_for(&unit);
    let out = call(&mut vm, &unit, "main::main", Vec::new()).expect("an unawaited async fn must not run");
    assert_eq!(int_of(&out), 42);
}

/// 2. `await` 拆包：拿到 `Future<int>` 里的 `int`。
#[test]
fn await_unwraps_value() {
    let src = r#"
async fn add1(n: int) -> int {
    return n + 1;
}

async fn main() -> int {
    let a: int = await add1(1);
    let b: int = await add1(a);
    return b;
}
"#;
    let unit = unit_of(src);
    let mut vm = vm_for(&unit);
    let out = call(&mut vm, &unit, "main::main", Vec::new()).expect("the run failed");
    assert_eq!(int_of(&out), 3);
}

/// 3. 嵌套：`async fn` 里 `await` 另一个 `async fn`。
///
/// 期望 `outer(5)`：`dbl(5)=10` → `dbl(10)=20` → `+1 = 21`。
#[test]
fn nested_await() {
    let src = r#"
async fn dbl(n: int) -> int {
    return n * 2;
}

async fn outer(n: int) -> int {
    let x: int = await dbl(n);
    let y: int = await dbl(x);
    return y + 1;
}

async fn main() -> int {
    return await outer(5);
}
"#;
    let unit = unit_of(src);
    let mut vm = vm_for(&unit);
    let out = call(&mut vm, &unit, "main::main", Vec::new()).expect("the run failed");
    assert_eq!(int_of(&out), 21);
}

/// 4. 幂等：同一个句柄 `await` 两次是同一个值。
///
/// `await` 的实现是"看到 `New`/`Suspended` 才驱动"，第二次进 `Await` 直接掏
/// 已完成的结果。要是没这道闸，第二次会拿空实参再跑一遍函数体 —— 参数个数不对，报错。
#[test]
fn await_twice_same_value() {
    let src = r#"
async fn seven() -> int {
    return 7;
}

async fn main() -> int {
    let h = seven();
    let a: int = await h;
    let b: int = await h;
    return a + b;
}
"#;
    let unit = unit_of(src);
    let mut vm = vm_for(&unit);
    let out = call(&mut vm, &unit, "main::main", Vec::new()).expect("the run failed");
    assert_eq!(int_of(&out), 14);
}
/// 5. **真挂起**：`await` 一个线程池任务，协程必须让出执行流再回来。
///
/// 这条是整个 B3 的验收点。以前 `await` 遇到 `Pending` 直接报错（"先 join"），
/// 现在它把协程**挂起**、把现场（`ip` / 值栈 / 帧栈）收回 `Coroutine`，
/// 执行器轮询到任务有结果后再从那条 `Await` 续跑。
///
/// `vm.suspends` 是唯一能从外面看见"它真的挂过"的证据：同步调用它永远是 0。
#[test]
fn await_thread_task_suspends() {
    let src = r#"
use std::thread;

fn heavy(n: int) -> int {
    let i = 0;
    let acc = 0;
    while i < n {
        acc = acc + i;
        i = i + 1;
    }
    return acc;
}

async fn slow(n: int) -> int {
    let h = thread::spawn(heavy, [n]);
    return (await h) as int;
}

async fn main() -> int {
    let a: int = await slow(1000);
    return a;
}
"#;
    let unit = unit_of(src);
    let mut vm = vm_for(&unit);
    let out = call(&mut vm, &unit, "main::main", Vec::new()).expect("the run failed");
    // 0 + 1 + ... + 999
    assert_eq!(int_of(&out), 499500);
    // `slow` 挂一次、`main` 跟着挂一次：至少 2 次。
    assert!(
        vm.suspends >= 2,
        "should have suspended for real, got {} times",
        vm.suspends
    );
}

/// 6. 挂起期间局部变量不能丢。
///
/// `slow` 在自己挂起前存了两个局部变量，醒来还要用 —— 它们住在协程自己的值栈里，
/// 换入换出必须原样搬回来。顺手也验证了"恢复后从正确的 `ip` 继续"：
/// 挂起点在 `let b` 那句，恢复后如果跳错了位置，`b` 会是错的。
#[test]
fn locals_survive_suspension() {
    let src = r#"
use std::thread;

fn work(n: int) -> int {
    return n * 2;
}

async fn step(n: int) -> int {
    let before: int = n + 1;
    let h = thread::spawn(work, [n]);
    let after: int = (await h) as int;
    return before * 100 + after;
}

async fn main() -> int {
    return await step(7);
}
"#;
    let unit = unit_of(src);
    let mut vm = vm_for(&unit);
    let out = call(&mut vm, &unit, "main::main", Vec::new()).expect("the run failed");
    // (7+1)*100 + 14 = 814
    assert_eq!(int_of(&out), 814);
    assert!(vm.suspends >= 2, "should have suspended for real, got {} times", vm.suspends);
}
/// 7. 活跃槽分析在**真实编译产物**上不漏槽、也不是整帧照搬。
///
/// 无栈协程靠这份描述符决定"挂起时存哪几格"。这里守两件事：
/// 含 `await` 的函数能算出挂起点；算出来的活跃集合**严格小于**整个槽窗口
/// （否则等于整条栈搬，改了个寂寞）。
#[test]
fn liveness_narrows_the_window() {
    let src = r#"
use std::thread;

fn work(n: int) -> int {
    return n * 2;
}

async fn step(n: int) -> int {
    let before: int = n + 1;
    let h = thread::spawn(work, [n]);
    let after: int = (await h) as int;
    return before * 100 + after;
}
"#;
    let unit = unit_of(src);
    let f = unit
        .functions
        .iter()
        .find(|f| f.name.ends_with("step"))
        .expect("cannot find step");
    let pts = rua::bytecode::liveness::suspend_points(f);
    assert_eq!(pts.len(), 1, "`step` has exactly one `await`");
    let live = &pts[0].live;
    assert!(!live.is_empty(), "something must be alive");
    assert!(
        live.len() < f.frame_slots as usize,
        "the live slots {} must not equal the whole window {}",
        live.len(),
        f.frame_slots
    );
    // 同步函数没有挂起点
    let w = unit
        .functions
        .iter()
        .find(|f| f.name.ends_with("work"))
        .expect("cannot find work");
    assert!(rua::bytecode::liveness::suspend_points(w).is_empty());
}
/// 8. **无栈**：挂起时只存活跃槽，不是整条栈。
///
/// 这是"无栈"和"有栈"唯一能从这个 API 外面看见的分界：`coro_snapshots()`
/// 给出的个数必须**小于**该函数的 `frame_slots`。要是哪次重构又变回搬整条栈，
/// 这条会立刻变红（而其它 7 条照样绿，因为语义没变）。
#[test]
fn suspend_snapshot_is_narrower_than_window() {
    let src = r#"
use std::thread;

fn work(n: int) -> int {
    return n * 2;
}

async fn step(n: int) -> int {
    let before: int = n + 1;
    let pad1: int = 111;
    let pad2: int = 222;
    let pad3: int = 333;
    let h = thread::spawn(work, [n]);
    let after: int = (await h) as int;
    return before * 100 + after + pad1 - pad1 + pad2 - pad2 + pad3 - pad3;
}

async fn main() -> int {
    return await step(7);
}
"#;
    let unit = unit_of(src);
    let step = unit
        .functions
        .iter()
        .find(|f| f.name.ends_with("step"))
        .expect("cannot find step");
    let mut vm = vm_for(&unit);
    let out = call(&mut vm, &unit, "main::main", Vec::new()).expect("the run failed");
    assert_eq!(int_of(&out), 814);

    let snaps = vm.coro_snapshots();
    assert!(!snaps.is_empty(), "some coroutine should leave a suspend snapshot");
    let mut found = false;
    for (n_saved, state) in snaps {
        if n_saved < step.frame_slots as usize {
            found = true;
        }
        // 状态号必须落在描述符范围内
        assert!(
            (state as usize) < rua::bytecode::liveness::suspend_points(step).len(),
            "state number {state} is out of bounds"
        );
    }
    assert!(
        found,
        "no coroutine snapshot is smaller than frame_slots={} — a whole stack is being copied again",
        step.frame_slots
    );
}

/// 描述符是**编译期**算好的（ADR-067 §11），不是运行期第一次挂起才现算。
///
/// 怎么证：只编译、不跑，`Function.suspend` 里就该有这条 `await` 的
/// 记录，`ip` 正好落在 `Op::Await` 上，活跃集合比整窗窄。
#[test]
fn suspend_desc_is_computed_at_compile_time() {
    let unit = unit_of(
        r#"
async fn inner(x: int) -> int {
    return x + 1;
}

async fn outer(n: int) -> int {
    let keep = n * 10;
    let got = await inner(n);
    return keep + got;
}

fn main() {
    return;
}
"#,
    );
    let f = unit
        .functions
        .iter()
        .find(|f| f.name.ends_with("outer"))
        .expect("cannot find outer");
    assert_eq!(f.suspend.len(), 1, "one await, one suspend point");
    let pt = &f.suspend[0];
    assert!(
        matches!(f.code[pt.ip as usize].op, Op::Await),
        "the suspend point ip should point exactly at Await"
    );
    assert!(
        (pt.live.len() as u32) < f.frame_slots as u32,
        "the live set {} must not fill the whole window {}",
        pt.live.len(),
        f.frame_slots
    );
    assert_eq!(pt.state, 0, "the first suspend point starts at state 0");
}

// ─────────────────────────────────────────────── 调度器与定时器（ADR-067 §13）

/// 抓 `print` 的输出：返回一个句柄，跑完再取。
fn capture(vm: &mut Vm) -> std::sync::Arc<std::sync::Mutex<String>> {
    let buf = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let sink = std::sync::Arc::clone(&buf);
    vm.set_output(move |s| {
        sink.lock().unwrap().push_str(s);
        sink.lock().unwrap().push('\n');
    });
    buf
}

/// 9. **两个协程真的交替推进**（就绪队列的验收点）。
///
/// 两个 `ticker` 各睡两次 `1ms`。如果调度器还是老的"谁 await 谁跑到完"，
/// 输出必然是 `A A B B`；有就绪队列才会是 `A B A B` —— 这一步不是风格差异，
/// 是"协作式多任务"与"加了断点的顺序调用"的唯一可见区别。
#[test]
fn two_coros_interleave() {
    let src = r#"
use std::time;

async fn ticker(tag: string, rounds: int) {
    let i = 0;
    while i < rounds {
        print(tag);
        await time::sleep(1);
        i = i + 1;
    }
    return;
}

async fn main() {
    let a = ticker("A", 2);
    let b = ticker("B", 2);
    await a;
    await b;
    return;
}
"#;
    let unit = unit_of(src);
    let mut vm = vm_for(&unit);
    let buf = capture(&mut vm);
    call(&mut vm, &unit, "main::main", Vec::new()).expect("the run failed");
    let printed = buf.lock().unwrap().clone();
    assert_eq!(printed, "A\nB\nA\nB\n", "the two coroutines should interleave, got: {printed:?}");
}

/// 10. `sleep` 睡的是**调度器**，不是线程。
///
/// `slow` 要睡 120ms；`quick` 是纯计算，几毫秒就跑完。要是 `sleep` 真的
/// 把线程挡住，`quick` 只能等它睡醒之后才开始（总耗时 ≥ 240ms，顺序 `slow` 在前）；
/// 现在 `quick` 应当在 sleep 期间跑完，总耗时就在 120ms 这一档。
#[test]
fn sleep_does_not_block_other_coros() {
    let src = r#"
use std::time;

async fn quick() {
    let i = 0;
    let acc = 0;
    while i < 20000 {
        acc = acc + i;
        i = i + 1;
    }
    print("quick");
    return;
}

async fn slow() {
    await time::sleep(120);
    print("slow");
    return;
}

async fn main() {
    let q = quick();
    let s = slow();
    await q;
    await s;
    return;
}
"#;
    let unit = unit_of(src);
    let mut vm = vm_for(&unit);
    let buf = capture(&mut vm);
    let t0 = std::time::Instant::now();
    call(&mut vm, &unit, "main::main", Vec::new()).expect("the run failed");
    let ms = t0.elapsed().as_millis();
    let printed = buf.lock().unwrap().clone();
    assert_eq!(
        printed, "quick\nslow\n",
        "`quick` should finish during the sleep instead of waiting behind it: {printed:?}"
    );
    assert!(
        ms < 200,
        "took {ms}ms: `sleep(120)` must not push `quick` back"
    );
}

/// 11. `sleep` 不会提前醒。
///
/// 定时器写错方向的经典后果是"立刻返回"（`at <= now` 判断反了、单位算错），
/// 而那种 bug 在功能测试里完全看不出来 —— 所以单独量一次墙钟。
#[test]
fn sleep_waits_at_least_the_requested_time() {
    let src = r#"
use std::time;

async fn main() {
    await time::sleep(60);
    return;
}
"#;
    let unit = unit_of(src);
    let mut vm = vm_for(&unit);
    let t0 = std::time::Instant::now();
    call(&mut vm, &unit, "main::main", Vec::new()).expect("the run failed");
    let ms = t0.elapsed().as_millis();
    assert!(ms >= 55, "slept {ms}ms, far less than the requested 60ms");
    assert!(ms < 500, "slept {ms}ms, far too long (timer not waking up?)");
}

/// 12. **在协程里创建协程 = 提交任务**，不 `await` 也会跑。
///
/// 这是 ADR-067 §13 明确定下的语义，也是就绪队列能有用处的前提：
/// 创建即入队。同步函数里没有调度器在转，那条惰性规则不变（见 `async_fn_is_lazy`）。
/// 副作用是"丢掉的句柄照样会执行"——它是任务，不是惰性求值表达式。
#[test]
fn coro_created_inside_coro_still_runs() {
    let src = r#"
use std::time;

async fn noise(n: int) {
    print("noise");
    return;
}

async fn main() {
    let dropped = noise(1);
    await time::sleep(5);
    print("main");
    return;
}
"#;
    let unit = unit_of(src);
    let mut vm = vm_for(&unit);
    let buf = capture(&mut vm);
    call(&mut vm, &unit, "main::main", Vec::new()).expect("the run failed");
    let printed = buf.lock().unwrap().clone();
    assert_eq!(
        printed, "noise\nmain\n",
        "created means queued: `noise` should finish while `main` sleeps: {printed:?}"
    );
}

/// 13. 描述符**过镜像不走样**（镜像 v2）：`is_async` 一位、挂起点一张表。
///
/// v1 里 `suspend` 是空的，VM 见到空就现算 —— 语义对，但 AOT 与"编译期定死"
/// 的说法都落不了地。v2 把这两样写进 `.ruab`，这里守三件事：
/// 编解码后 `is_async` 还是真、挂起点还在原处、解出来的 `Unit` 换个新 `Vm`
/// **照样能跑**（不是只有字节对得上、跑起来才炸）。
#[test]
fn image_carries_async_shape() {
    let src = r#"
use std::time;

async fn inner(x: int) -> int {
    return x + 1;
}

async fn outer(n: int) -> int {
    let keep = n * 10;
    await time::sleep(1);
    let got = await inner(n);
    return keep + got;
}

async fn main() -> int {
    return await outer(4);
}

fn plain(n: int) -> int {
    return n * 2;
}
"#;
    let unit = unit_of(src);
    let bytes = rua::bytecode::image::encode(&unit);
    let back = rua::bytecode::image::decode(&bytes).expect("cannot decode it back");

    let find = |u: &rua::Unit, name: &str| {
        u.functions
            .iter()
            .position(|f| f.name.ends_with(name))
            .unwrap_or_else(|| panic!("cannot find {name}"))
    };

    let o = find(&back, "outer");
    let f = &back.functions[o];
    assert!(f.is_async, "`outer` should still be async after a round trip through the image");
    assert_eq!(f.suspend.len(), 2, "`outer` has two `await`s");
    assert!(
        f.suspend.iter().all(|p| back.functions[o]
            .code
            .get(p.ip as usize)
            .is_some_and(|i| matches!(i.op, Op::Await))),
        "every suspend point should point at an `Await`"
    );

    let p = find(&back, "plain");
    assert!(!back.functions[p].is_async, "a sync function must not be marked async");
    assert!(back.functions[p].suspend.is_empty());

    // 真的跑一遍：描述符对了但恢复路径错了的话，这里会挂。
    // 再解一份而不是复用 `back`：`attach_unit` 要 `Arc`，而上面那些断言
    // 借的是解码结果里的字段。
    let run_unit = std::sync::Arc::new(rua::bytecode::image::decode(&bytes).expect("decode once more"));
    let mut vm = Vm::new();
    rua::std::install(&mut vm);
    vm.attach_unit(std::sync::Arc::clone(&run_unit));
    let out = call(&mut vm, &run_unit, "main::main", Vec::new());
    assert_eq!(int_of(&out.expect("the run failed")), 45, "4*10 + (4+1)");
}

/// 14. 宿主帧驱动的非阻塞泵：`spawn_coro` 提交、`pump` 不睡不等、跨调用保留挂起现场。
///
/// `pump` 和 `drive` 的差别是这一条的全部：后者睡觉等到完成，前者没活干就返回，
/// 宿主可以每帧调一次（`budget` 是这一帧最多推几次）。
#[test]
fn pump_is_non_blocking_and_resumes_later() {
    let src = r#"
use std::time;

async fn job(tag: string) {
    print(tag);
    await time::sleep(40);
    print(tag);
    return;
}

fn plain(n: int) -> int {
    return n * 2;
}
"#;
    let unit = unit_of(src);
    let mut vm = vm_for(&unit);
    let buf = capture(&mut vm);

    let job = Vm::find(&unit, "main::job").expect("job");
    let plain = Vm::find(&unit, "main::plain").expect("plain");
    assert!(Vm::is_async_fn(&unit, job));
    assert!(!Vm::is_async_fn(&unit, plain));

    let tag = vm.host_string("job");
    let coro = vm.spawn_coro(job, vec![tag]).expect("spawn");
    assert_eq!(vm.coro_state(coro), Some(rua::CoroState::New));
    assert_eq!(vm.pending_coros(), 1);

    // 第一次泵：跑到 sleep 就挂起，立刻返回（远小于 40ms）
    let t0 = std::time::Instant::now();
    let rep = vm.pump(16);
    assert!(
        t0.elapsed() < std::time::Duration::from_millis(30),
        "pump must not wait for the timer: took {:?}",
        t0.elapsed()
    );
    assert_eq!(rep.polled, 1);
    assert_eq!(rep.finished, 0);
    assert_eq!(rep.pending, 1);
    assert!(rep.errors.is_empty());
    assert_eq!(buf.lock().unwrap().clone(), "job\n");
    assert_eq!(vm.coro_state(coro), Some(rua::CoroState::Suspended));

    // 没到点的空泵不推任何东西
    let rep = vm.pump(16);
    assert_eq!(rep.polled, 0);
    assert_eq!(rep.pending, 1);

    // 等定时器过去，逐帧泵直到完成
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    let mut done = false;
    while std::time::Instant::now() < deadline {
        let rep = vm.pump(16);
        if rep.finished == 1 {
            done = true;
            assert_eq!(rep.pending, 0);
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(done, "the timer-backed coroutine should finish");
    assert_eq!(buf.lock().unwrap().clone(), "job\njob\n");
    assert_eq!(vm.coro_state(coro), Some(rua::CoroState::Done));
}

/// 15. 预算 + 父子唤醒：`pump(1)` 只推一步；父协程在 `await` 子协程时，
/// 子完成后的下一次泵会在同一预算内唤醒父协程并跑完。
#[test]
fn pump_budget_and_parent_wakeup() {
    let src = r#"
async fn child(x: int) -> int {
    return x + 1;
}

async fn parent() -> int {
    return await child(40);
}

async fn bad() {
    let x = 1 / 0;
    return;
}
"#;
    let unit = unit_of(src);
    let mut vm = vm_for(&unit);

    let parent = Vm::find(&unit, "main::parent").expect("parent");
    let p = vm.spawn_coro(parent, Vec::new()).expect("spawn parent");
    let rep = vm.pump(1);
    assert_eq!(rep.polled, 1, "budget=1 polls exactly one coroutine");
    assert_eq!(rep.finished, 0);
    assert_eq!(rep.pending, 2, "parent suspended + child queued");

    let mut guard = 0;
    while vm.coro_state(p) != Some(rua::CoroState::Done) && guard < 10 {
        let rep = vm.pump(1);
        assert!(rep.polled <= 1);
        guard += 1;
    }
    assert_eq!(vm.coro_state(p), Some(rua::CoroState::Done));
    assert_eq!(vm.pending_coros(), 0);

    // 失败不 panic：记在报告与 coro_failure 里
    let bad = Vm::find(&unit, "main::bad").expect("bad");
    let b = vm.spawn_coro(bad, Vec::new()).expect("spawn bad");
    let rep = vm.pump(16);
    assert_eq!(rep.failed, 1);
    assert_eq!(rep.finished, 0);
    assert!(rep.errors.iter().any(|e| e.contains("bad")), "errors: {:?}", rep.errors);
    assert!(vm.coro_failure(b).is_some());
    assert_eq!(vm.coro_state(b), Some(rua::CoroState::Failed));
    assert_eq!(vm.pending_coros(), 0);
}