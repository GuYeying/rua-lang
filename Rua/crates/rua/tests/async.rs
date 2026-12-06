//! `async` / `await`：真协程（ADR-067 B3）。
//!
//! 守四件事，每一条都是"看起来对、其实语义分叉"的位置：
//!
//! 1. **惰性**：调 `async fn` 只建协程，函数体一行都不跑 —— 用"体里除零"
//!    来证：不 `await` 就绝不报错。
//! 2. **`await` 取值**：`await` 拿到的是 `Future<T>` 里面的 `T`，不是句柄本身。
//! 3. **嵌套**：`async fn` 里 `await` 另一个 `async fn`，驱动是递归的。
//! 4. **幂等**：同一个句柄 `await` 两次拿同一个值，不重跑、不报"任务还没结束"。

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
    assert!(errors.is_empty(), "分析阶段就错了：{errors:?}");
    let mut cc = Compiler::new(Box::new(loader));
    for h in rua::std::hosts() {
        cc = cc.with_host(h.name, h.params.len());
    }
    cc.compile_graph(&graph).expect("编译失败")
}

fn vm_for(unit: &Arc<rua::Unit>) -> Vm {
    let mut vm = Vm::new();
    rua::std::install(&mut vm);
    vm.attach_unit(Arc::clone(unit));
    vm
}

/// 跑一个函数；入口是 `async fn` 时它会返回 `Future`，再 `await` 一次拆包。
fn call(vm: &mut Vm, unit: &rua::Unit, name: &str, args: Vec<Value>) -> Result<Value, rua::RuaError> {
    let idx = Vm::find(unit, name).unwrap_or_else(|| panic!("找不到 {name}"));
    let out = vm.run(unit, idx, args)?;
    match &out {
        Value::Future(_) => vm.await_value(&out),
        _ => Ok(out),
    }
}

fn int_of(v: &Value) -> i64 {
    match v {
        Value::Int(i) => *i,
        other => panic!("期望 int，实际 {other:?}"),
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
    let out = call(&mut vm, &unit, "main::main", Vec::new()).expect("没 await 的 async fn 不该执行");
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
    let out = call(&mut vm, &unit, "main::main", Vec::new()).expect("跑挂了");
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
    let out = call(&mut vm, &unit, "main::main", Vec::new()).expect("跑挂了");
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
    let out = call(&mut vm, &unit, "main::main", Vec::new()).expect("跑挂了");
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
    let out = call(&mut vm, &unit, "main::main", Vec::new()).expect("跑挂了");
    // 0 + 1 + ... + 999
    assert_eq!(int_of(&out), 499500);
    // `slow` 挂一次、`main` 跟着挂一次：至少 2 次。
    assert!(
        vm.suspends >= 2,
        "应当真的挂起过，实际 {} 次",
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
    let out = call(&mut vm, &unit, "main::main", Vec::new()).expect("跑挂了");
    // (7+1)*100 + 14 = 814
    assert_eq!(int_of(&out), 814);
    assert!(vm.suspends >= 2, "应当真的挂起过，实际 {} 次", vm.suspends);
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
        .expect("找不到 step");
    let pts = rua::bytecode::liveness::suspend_points(f);
    assert_eq!(pts.len(), 1, "`step` 里只有一个 `await`");
    let live = &pts[0].live;
    assert!(!live.is_empty(), "至少得有东西活着");
    assert!(
        live.len() < f.frame_slots as usize,
        "活跃槽 {} 不该等于整个窗口 {}",
        live.len(),
        f.frame_slots
    );
    // 同步函数没有挂起点
    let w = unit
        .functions
        .iter()
        .find(|f| f.name.ends_with("work"))
        .expect("找不到 work");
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
        .expect("找不到 step");
    let mut vm = vm_for(&unit);
    let out = call(&mut vm, &unit, "main::main", Vec::new()).expect("跑挂了");
    assert_eq!(int_of(&out), 814);

    let snaps = vm.coro_snapshots();
    assert!(!snaps.is_empty(), "应当有协程留下挂起快照");
    let mut found = false;
    for (n_saved, state) in snaps {
        if n_saved < step.frame_slots as usize {
            found = true;
        }
        // 状态号必须落在描述符范围内
        assert!(
            (state as usize) < rua::bytecode::liveness::suspend_points(step).len(),
            "状态号 {state} 越界"
        );
    }
    assert!(
        found,
        "没有任何协程的快照小于 frame_slots={} —— 又变回搬整条栈了",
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
        .expect("找不到 outer");
    assert_eq!(f.suspend.len(), 1, "一条 await 一个挂起点");
    let pt = &f.suspend[0];
    assert!(
        matches!(f.code[pt.ip as usize].op, Op::Await),
        "挂起点 ip 应该正好指着 Await"
    );
    assert!(
        (pt.live.len() as u32) < f.frame_slots as u32,
        "活跃集合 {} 不该顶满整窗 {}",
        pt.live.len(),
        f.frame_slots
    );
    assert_eq!(pt.state, 0, "第一个挂起点状态号从 0 起");
}