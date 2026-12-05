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
    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = rua::ExternalSymbols::default();
    rua::std::declare(&mut ext);
    let graph = rua::load_module_graph_with("main", &loader, &ext);
    let errors: Vec<&String> = graph
        .modules
        .iter()
        .flat_map(|m| m.diagnostics.iter().map(|d| &d.message))
        .collect();
    assert!(errors.is_empty(), "分析阶段不该有错：{errors:?}");
    let mut cc = Compiler::new(Box::new(loader));
    for h in rua::std::hosts() {
        cc = cc.with_host(h.name, h.params.len());
    }
    cc.compile_graph(&graph).expect("编译失败")
}

/// 解释器跑一遍，收 stdout 与错误文案。
fn run_interp(unit: &rua::Unit) -> (String, Option<String>) {
    let mut vm = Vm::new();
    rua::std::install(&mut vm);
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
