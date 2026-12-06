//! AOT 端到端（ADR-047）：源码 → 镜像 → 独立 exe → 跑起来，逐字比对。
//!
//! `#[ignore]`：这两条要真的调 `cargo rustc` 链一次运行时（本机 10~20 s），
//! 而且要有一个能用的链接器。跑到就是证据：
//!
//! ```text
//! cargo test -p rua-aot -- --ignored
//! ```
//!
//! 断言分三层，缺一层就测不出东西：
//! 1. 产物**输出**与解释器逐字一致（语义没分叉）；
//! 2. 产物**确实装了**机器码（`RUA_AOT_TRACE` 报的个数 == 编译时编的个数）——
//!    否则"输出一样"可能只是解释器在跑，测试毫无意义；
//! 3. 抛错路径也在机器码里（除零在编译过的函数体内）。

use std::process::Command;

use rua::core::MemoryLoader;
use rua::{Compiler, Vm};

const SRC: &str = r#"
fn fib(n: int) -> int {
    if n < 2 { return n; }
    return fib(n - 1) + fib(n - 2);
}

fn hot(n: int) -> int {
    let i = 0;
    let acc = 0;
    while i < n {
        if i % 2 == 0 { acc = acc + i * 2 - 1; } else { acc = acc - i; }
        i = i + 1;
    }
    return acc;
}

fn fhot(n: int) -> float {
    let x = 1.0;
    let i = 0;
    while i < n {
        x = x * 1.0000001 + 0.5;
        if x > 1000.0 { x = x - 999.5; }
        i = i + 1;
    }
    return x;
}

fn main() {
    print(hot(1000));
    print(fib(15));
    print(hot(7) > 20);
    print(-hot(3));
    print(fhot(5000));
    print(fhot(3) < 1.0);
    print(1 + 1.5);
}
"#;

const DIV_ZERO: &str = r#"
fn bad(n: int) -> int {
    let i = 0;
    let s = 0;
    while i <= n {
        s = 100 / (n - i);
        i = i + 1;
    }
    return s;
}

fn main() {
    print(bad(3));
}
"#;

fn unit_of(src: &str) -> std::sync::Arc<rua::Unit> {
    try_unit_of(src).unwrap_or_else(|e| panic!("编译失败：{e}"))
}

/// 同 [`unit_of`]，但把失败当返回值 —— 差分测试要能跳过编不过的样例。
fn try_unit_of(src: &str) -> Result<std::sync::Arc<rua::Unit>, String> {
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
    if !errors.is_empty() {
        return Err(format!("分析阶段就错了：{errors:?}"));
    }
    let mut cc = Compiler::new(Box::new(loader));
    for h in rua::std::hosts() {
        cc = cc.with_host(h.name, h.params.len());
    }
    cc.compile_graph(&graph).map_err(|e| format!("{e:?}"))
}

/// 解释器跑一遍，收 stdout 与错误文案。
fn run_interp(unit: &std::sync::Arc<rua::Unit>) -> (String, Option<String>) {
    let mut vm = Vm::new();
    rua::std::install(&mut vm);
    // 含 `await` 的入口要当协程推，`run_coro` 需要一份 `Arc<Unit>`。
    // 不交底就只会拿到一句"推协程前要先把 unit 装进来"——壳里就是踩的这个坑。
    vm.attach_unit(std::sync::Arc::clone(unit));
    let buf = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let sink = buf.clone();
    vm.set_output(move |s| {
        sink.lock().unwrap().push_str(&format!("{s}\n"));
    });
    let r = vm.call(unit, "main::main");
    let text = buf.lock().unwrap().clone();
    (text, r.err().map(|e| e.to_string()))
}

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("rua-aot-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&d).expect("建不了临时目录");
    d
}

fn build_exe(tag: &str, unit: &rua::Unit) -> (std::path::PathBuf, std::path::PathBuf, usize) {
    let bytes = rua::bytecode::image::encode(unit);
    let dir = temp_dir(tag);
    let out = dir.join(format!("app{}", std::env::consts::EXE_SUFFIX));
    let rep = rua_aot::build_image(&bytes, &out, &rua_aot::Options::default())
        .unwrap_or_else(|e| panic!("AOT 构建失败：{e}"));
    assert!(
        rep.n > 0,
        "一个函数都没进机器码，这条测试就退化成\"runner + 解释器\"了：{:?}",
        rep.skipped
    );
    (dir, out, rep.n)
}

#[test]
#[ignore = "要调 cargo 链接一次运行时（十几秒）"]
fn aot_exe_matches_the_interpreter() {
    let unit = unit_of(SRC);
    let (want, err) = run_interp(&unit);
    assert!(err.is_none(), "解释器这边就不该错：{err:?}");
    assert_eq!(want.lines().count(), 7, "程序应该打印七行：{want:?}");

    let (dir, exe, n) = build_exe("same", &unit);
    let out = Command::new(&exe)
        .env("RUA_AOT_TRACE", "1")
        .output()
        .expect("跑不了 AOT 产物");
    let stdout = String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n");
    let stderr = String::from_utf8_lossy(&out.stderr);

    assert!(
        out.status.success(),
        "产物退出码 {:?}：{stderr}",
        out.status.code()
    );
    assert_eq!(stdout.trim_end(), want.trim_end(), "输出该逐字一致");
    // 关键的一层：机器码真的装上了，不是悄悄退回解释器。
    assert!(
        stderr.contains(&format!("装了 {n} 个 native 函数")),
        "机器码没装上：{stderr}"
    );

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
#[ignore = "要调 cargo 链接一次运行时（十几秒）"]
fn aot_exe_reports_the_same_runtime_error() {
    let unit = unit_of(DIV_ZERO);
    let (_, err) = run_interp(&unit);
    let want = err.expect("解释器这边应该除零");

    let (dir, exe, _) = build_exe("err", &unit);
    let out = Command::new(&exe).output().expect("跑不了 AOT 产物");
    let stderr = String::from_utf8_lossy(&out.stderr).replace("\r\n", "\n");
    // `print(bad(3))` 在打印之前就抛了，所以 stdout 应该空的。
    assert!(out.stdout.is_empty(), "不该有输出");
    assert_eq!(out.status.code(), Some(1), "抛错应该退出码 1");
    assert!(
        stderr.contains(&format!("运行时错误：{want}")),
        "错误文案该一致\n想要：{want}\n实际：{stderr}"
    );

    let _ = std::fs::remove_dir_all(dir);
}

/// 差分测试：`examples/` 下每个样例，解释器与 AOT 产物必须给出同样的 stdout、
/// 同样的"抛不抛错"、同样的错误文案。
///
/// 为什么这条比两条定点测试重要：静态 tier 的快路径会**跳过运行期的 tag 检查**，
/// 前提是"槽里一定是那个类型"这条契约成立。契约一旦被某个新的写槽路径破坏，
/// AOT 会静默算错而不是抛错 —— 定点测试抓不到，只有全语料对跑才抓得到。
#[test]
#[ignore = "要调 cargo 链接一次运行时（每个样例十几秒）"]
fn aot_exe_matches_the_interpreter_on_examples() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples");
    let mut files: Vec<std::path::PathBuf> = std::fs::read_dir(&dir)
        .expect("找不到 examples/")
        .filter_map(|e| {
            let p = e.ok()?.path();
            (p.extension()? == "rua").then_some(p)
        })
        .collect();
    files.sort();
    assert!(!files.is_empty(), "examples/ 里没有 .rua");

    let mut compared = 0usize;
    let mut natives = 0usize;
    let mut skipped: Vec<String> = Vec::new();

    for path in files {
        let name = path.file_stem().unwrap().to_string_lossy().to_string();
        let src = std::fs::read_to_string(&path).expect("读不了样例");
        let unit = match try_unit_of(&src) {
            Ok(u) => u,
            Err(e) => {
                skipped.push(format!("{name}: {e}"));
                continue;
            }
        };
        let (want, want_err) = run_interp(&unit);
        let (tmp, exe, n) = build_exe(&format!("ex-{name}"), &unit);
        let out = Command::new(&exe)
            .env("RUA_AOT_TRACE", "1")
            .output()
            .expect("跑不了 AOT 产物");
        let got = String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n");
        let errtxt = String::from_utf8_lossy(&out.stderr).replace("\r\n", "\n");

        assert_eq!(
            got.trim_end(),
            want.trim_end(),
            "[{name}] 输出与解释器不一致\nAOT：{got:?}\n解释器：{want:?}\n产物 stderr：{errtxt}"
        );
        match &want_err {
            None => assert!(
                out.status.success(),
                "[{name}] 解释器没报错，产物却退出 {:?}\n{errtxt}",
                out.status.code()
            ),
            Some(w) => {
                assert_eq!(
                    out.status.code(),
                    Some(1),
                    "[{name}] 解释器抛错，产物退出码应为 1\n{errtxt}"
                );
                assert!(
                    errtxt.contains(&format!("运行时错误：{w}")),
                    "[{name}] 错误文案不一致\n想要：{w}\n实际：{errtxt}"
                );
            }
        }
        natives += n;
        compared += 1;
        let _ = std::fs::remove_dir_all(tmp);
    }

    eprintln!("差分对齐 {compared} 个样例，机器码函数合计 {natives} 个");
    if !skipped.is_empty() {
        eprintln!("跳过 {} 个：{skipped:?}", skipped.len());
    }
    assert!(compared >= 10, "对上的样例太少：{compared}");
    assert!(natives > 0, "一个函数都没编进机器码");
}

/// 含 `async` 的程序在 AOT 产物里**必须跑对**。
///
/// 这一档不做状态机降低：含 `Await` / `CallAsync` / `MakeFuture` 的函数不在
/// 机器码支持面里，编的时候会**跳过去**，运行期由同一个解释器接手。所以这条
/// 测试要同时钉两件事：
///
/// 1. 语义没分叉 —— 产物 stdout 与解释器逐字一致（协程调度、`sleep`、跨层
///    `await` 都得对）；
/// 2. **同一个 exe 里两套执行方式共存** —— 机器码那几个函数（`hot`）照样装上了。
///
/// 第二条最容易坏：壳里少一句 `attach_unit`，异步入口就会报"推协程前要先把
/// unit 装进来"，而纯同步的样例完全测不出来。
#[test]
#[ignore = "要调 cargo 链接一次运行时（十几秒）"]
fn aot_exe_runs_async_the_same_way() {
    const ASYNC_SRC: &str = r#"
use std::time;

fn hot(n: int) -> int {
    let i = 0;
    let acc = 0;
    while i < n {
        acc = acc + i * 2 - 1;
        i = i + 1;
    }
    return acc;
}

async fn part(lo: int, hi: int) -> int {
    let s = 0;
    let i = lo;
    while i < hi {
        s = s + i;
        i = i + 1;
    }
    return s;
}

async fn main() {
    print(hot(1000));
    let a = part(0, 1000);
    let b = part(1000, 2000);
    await time::sleep(2);
    let x = await a;
    let y = await b;
    print(x + y);
    print(x > y);
}
"#;
    let unit = unit_of(ASYNC_SRC);
    let (want, err) = run_interp(&unit);
    assert!(err.is_none(), "解释器这边就不该错：{err:?}");
    assert_eq!(want.lines().count(), 3, "应该打印三行：{want:?}");

    let (dir, exe, n) = build_exe("async", &unit);
    let out = Command::new(&exe)
        .env("RUA_AOT_TRACE", "1")
        .output()
        .expect("跑不了 AOT 产物");
    let stdout = String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "产物退出码 {:?}：{stderr}",
        out.status.code()
    );
    assert_eq!(stdout.trim_end(), want.trim_end(), "异步路径输出该逐字一致");
    assert!(
        stderr.contains(&format!("装了 {n} 个 native 函数")),
        "机器码没装上：{stderr}"
    );

    let _ = std::fs::remove_dir_all(dir);
}