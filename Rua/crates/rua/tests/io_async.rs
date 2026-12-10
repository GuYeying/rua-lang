//! `std.io` 的异步版（ADR-068）：同一条磁盘操作，跑在池线程上。
//!
//! 守三件事：
//!
//! 1. **语义对齐同步版**：读不到给 `None`、写进去了、`list_dir` 能列。
//! 2. **结论对**：多个协程同时读同一个文件，各自拿到的都是完整内容
//!    （池线程 + `Completions` 的投递没串线）。
//! 3. **不挡调度器**：`await` 一个慢读的同时别的协程还在推进。
//!
//! 这一层默认不开：`rua` 的 `io` feature 关着时整文件不编译。
#![cfg(feature = "io")]

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use rua::core::MemoryLoader;
use rua::{Compiler, Vm};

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

fn run(src: &str) -> Vec<String> {
    let unit = unit_of(src);
    let mut vm = Vm::new();
    rua::std::install(&mut vm);
    vm.attach_unit(Arc::clone(&unit));
    let buf = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let sink = std::sync::Arc::clone(&buf);
    vm.set_output(move |s| sink.lock().unwrap().push(s.to_string()));
    // 从 `main::main` 进（索引 0 是 std 里的函数，不是入口）。
    let idx = Vm::find(&unit, "main::main").expect("cannot find the entry point");
    let out = vm
        .run(&unit, idx, Vec::new())
        .unwrap_or_else(|e| panic!("the run failed: {}", e.message));
    // 入口是 `async fn`：跑完拿到的是句柄，`await` 一次才算真结束。
    if matches!(out, rua::Value::Future(_)) {
        vm.await_value(&out)
            .unwrap_or_else(|e| panic!("the run failed: {}", e.message));
    }
    let out = buf.lock().unwrap().clone();
    out
}

/// 每个测试用自己的临时文件，别互相踩。
fn temp_path(tag: &str) -> String {
    let n = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir();
    dir.join(format!("rua_io_async_{tag}_{n}.txt"))
        .to_string_lossy()
        .to_string()
}

#[test]
fn async_io_matches_the_blocking_versions() {
    let p = temp_path("roundtrip");
    let src = format!(
        r#"
use std::io;

async fn main() {{
    await io::write_text_async("{p}", "hello");
    await io::append_text_async("{p}", "\nworld");
    let text = (await io::read_text_async("{p}")) as string;
    print(text);
    print(await io::exists_async("{p}"));
    // 读不到：给 `None`，不抛（和同步版一致）。
    print(await io::read_text_async("{p}.nope"));
    print(await io::exists_async("{p}.nope") );
    // 列目录：至少能列出自己刚写的这个文件。
    let names = (await io::list_dir_async("{dir}")) as array;
    let hit = names.contains("{name}");
    print(hit);
    return;
}}
"#,
        p = p.replace('\\', "\\\\"),
        dir = std::env::temp_dir().to_string_lossy().replace('\\', "\\\\"),
        name = std::path::Path::new(&p)
            .file_name()
            .unwrap()
            .to_string_lossy(),
    );
    let out = run(&src);
    // `print` 按调用计数：一次 `print("a\nb")` 就是一条记录，里面带换行。
    assert_eq!(
        out,
        vec!["hello\nworld", "true", "None", "false", "true"],
        "the async version does not match the sync one"
    );
    let _ = std::fs::remove_file(&p);
}

#[test]
fn concurrent_reads_all_get_the_whole_file() {
    let p = temp_path("concurrent");
    // 3 MB：大到不太可能在一个时间片里全做完，又小到不拖测试。
    let body = "0123456789abcdef".repeat(3 * 1024 * 1024 / 16);
    std::fs::write(&p, &body).unwrap();

    let src = format!(
        r#"
use std::io;

async fn reader(tag: int) -> int {{
    let s = (await io::read_text_async("{p}")) as string;
    return s.len();
}}

async fn main() {{
    let a = reader(0);
    let b = reader(1);
    let c = reader(2);
    let d = reader(3);
    print(await a);
    print(await b);
    print(await c);
    print(await d);
    return;
}}
"#,
        p = p.replace('\\', "\\\\")
    );
    let out = run(&src);
    let expect = vec![body.len().to_string(); 4];
    assert_eq!(out, expect, "concurrent reads got crossed");
    let _ = std::fs::remove_file(&p);
}

#[test]
fn awaiting_io_does_not_stop_other_coroutines() {
    let p = temp_path("ticker");
    // 48 MB：ticker 五跳合计约 5 ms，这个量的读（哪怕全在系统缓存里）要十几
    // 毫秒，才留得住"读还没完、ticker 已经在动"的窗口。4 MB 太小 —— 读跑得比
    // 第一跳还快，测试会 flaky。
    let body = "x".repeat(48 * 1024 * 1024);
    std::fs::write(&p, &body).unwrap();

    // 读 48 MB 的同时，另一个协程要能推进若干次。次数取 `>= 1` 而不是精确值：
    // 池线程快慢取决于盘，写死数字就会 flaky。
    let src = format!(
        r#"
use std::io;
use std::time;

async fn ticker(n: int) -> int {{
    let i = 0;
    while i < n {{
        print("tick");
        await time::sleep(1);
        i = i + 1;
    }}
    return i;
}}

async fn main() {{
    let t = ticker(5);
    let s = (await io::read_text_async("{p}")) as string;
    print(s.len());
    print(await t);
    return;
}}
"#,
        p = p.replace('\\', "\\\\")
    );
    let out = run(&src);
    let ticks = out.iter().filter(|l| *l == "tick").count();
    assert_eq!(out.len(), ticks + 2, "unexpected output shape: {out:?}");
    assert_eq!(out[out.len() - 1], "5", "the ticker did not finish: {out:?}");
    assert_eq!(out[ticks], body.len().to_string(), "the read length is wrong");
    assert!(ticks >= 1, "the scheduler never yielded during the read: {out:?}");
    let _ = std::fs::remove_file(&p);
}