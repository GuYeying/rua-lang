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
    try_unit_of(src).unwrap_or_else(|e| panic!("compilation failed: {e}"))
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
        return Err(format!("the analysis pass already failed: {errors:?}"));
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
    std::fs::create_dir_all(&d).expect("cannot create the temp directory");
    d
}

fn build_exe(tag: &str, unit: &rua::Unit) -> (std::path::PathBuf, std::path::PathBuf, usize) {
    let bytes = rua::bytecode::image::encode(unit);
    let dir = temp_dir(tag);
    let out = dir.join(format!("app{}", std::env::consts::EXE_SUFFIX));
    let rep = rua_aot::build_image(&bytes, &out, &rua_aot::Options::default())
        .unwrap_or_else(|e| panic!("AOT build failed: {e}"));
    assert!(
        rep.n > 0,
        "no function reached machine code, so this is interpreter against interpreter: {:?}",
        rep.skipped
    );
    (dir, out, rep.n)
}

#[test]
#[ignore = "invokes cargo to link the runtime once (about ten seconds)"]
fn aot_exe_matches_the_interpreter() {
    let unit = unit_of(SRC);
    let (want, err) = run_interp(&unit);
    assert!(err.is_none(), "the interpreter side should not fail: {err:?}");
    assert_eq!(want.lines().count(), 7, "the program should print seven lines: {want:?}");

    let (dir, exe, n) = build_exe("same", &unit);
    let out = Command::new(&exe)
        .env("RUA_AOT_TRACE", "1")
        .output()
        .expect("cannot run the AOT artifact");
    let stdout = String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n");
    let stderr = String::from_utf8_lossy(&out.stderr);

    assert!(
        out.status.success(),
        "artifact exit code {:?}: {stderr}",
        out.status.code()
    );
    assert_eq!(stdout.trim_end(), want.trim_end(), "the output should match exactly");
    // 关键的一层：机器码真的装上了，不是悄悄退回解释器。
    assert!(
        stderr.contains(&format!("installed {n} native functions")),
        "machine code was not installed: {stderr}"
    );

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
#[ignore = "invokes cargo to link the runtime once (about ten seconds)"]
fn aot_exe_reports_the_same_runtime_error() {
    let unit = unit_of(DIV_ZERO);
    let (_, err) = run_interp(&unit);
    let want = err.expect("the interpreter side should divide by zero");

    let (dir, exe, _) = build_exe("err", &unit);
    let out = Command::new(&exe).output().expect("cannot run the AOT artifact");
    let stderr = String::from_utf8_lossy(&out.stderr).replace("\r\n", "\n");
    // `print(bad(3))` 在打印之前就抛了，所以 stdout 应该空的。
    assert!(out.stdout.is_empty(), "there should be no output");
    assert_eq!(out.status.code(), Some(1), "a thrown error should exit with 1");
    assert!(
        stderr.contains(&format!("runtime error: {want}")),
        "the messages should match\nexpected: {want}\nactual: {stderr}"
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
#[ignore = "invokes cargo to link the runtime once per sample (about ten seconds)"]
fn aot_exe_matches_the_interpreter_on_examples() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples");
    let mut files: Vec<std::path::PathBuf> = std::fs::read_dir(&dir)
        .expect("cannot find examples/")
        .filter_map(|e| {
            let p = e.ok()?.path();
            (p.extension()? == "rua").then_some(p)
        })
        .collect();
    files.sort();
    assert!(!files.is_empty(), "no .rua files in examples/");

    let mut compared = 0usize;
    let mut natives = 0usize;
    let mut skipped: Vec<String> = Vec::new();

    for path in files {
        let name = path.file_stem().unwrap().to_string_lossy().to_string();
        let src = std::fs::read_to_string(&path).expect("cannot read the sample");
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
            .expect("cannot run the AOT artifact");
        let got = String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n");
        let errtxt = String::from_utf8_lossy(&out.stderr).replace("\r\n", "\n");

        assert_eq!(
            got.trim_end(),
            want.trim_end(),
            "[{name}] output differs from the interpreter\nAOT: {got:?}\ninterpreter: {want:?}\nartifact stderr: {errtxt}"
        );
        match &want_err {
            None => assert!(
                out.status.success(),
                "[{name}] the interpreter reported nothing, but the artifact exited {:?}\n{errtxt}",
                out.status.code()
            ),
            Some(w) => {
                assert_eq!(
                    out.status.code(),
                    Some(1),
                    "[{name}] the interpreter threw, so the artifact should exit 1\n{errtxt}"
                );
                assert!(
                    errtxt.contains(&format!("runtime error: {w}")),
                    "[{name}] the messages differ\nexpected: {w}\nactual: {errtxt}"
                );
            }
        }
        natives += n;
        compared += 1;
        let _ = std::fs::remove_dir_all(tmp);
    }

    eprintln!("differential run: {compared} samples matched, {natives} functions in machine code");
    if !skipped.is_empty() {
        eprintln!("skipped {}: {skipped:?}", skipped.len());
    }
    assert!(compared >= 10, "too few samples matched: {compared}");
    assert!(natives > 0, "no function reached machine code");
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
#[ignore = "invokes cargo to link the runtime once (about ten seconds)"]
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
    assert!(err.is_none(), "the interpreter side should not fail: {err:?}");
    assert_eq!(want.lines().count(), 3, "the program should print three lines: {want:?}");

    let (dir, exe, n) = build_exe("async", &unit);
    let out = Command::new(&exe)
        .env("RUA_AOT_TRACE", "1")
        .output()
        .expect("cannot run the AOT artifact");
    let stdout = String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "artifact exit code {:?}: {stderr}",
        out.status.code()
    );
    assert_eq!(stdout.trim_end(), want.trim_end(), "the async path output should match exactly");
    assert!(
        stderr.contains(&format!("installed {n} native functions")),
        "machine code was not installed: {stderr}"
    );

    let _ = std::fs::remove_dir_all(dir);
}