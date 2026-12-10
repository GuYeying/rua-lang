//! `std.io` 的破坏性操作（删除 / 改名 / 建目录）与 `std.path`（ADR-081）。
//!
//! 守四件事：
//!
//! 1. `mkdir` 是递归的、已存在不算错；`remove` 删文件与空目录；`rename` 真的换位置。
//! 2. 失败**抛错**而不是静默 `false` —— 尤其是 `remove` 一个不存在的路径。
//! 3. 异步版与同步版语义一致（ADR-068 的口径）。
//! 4. `std.path` 只看字符串：不碰文件系统、`/` 与 `\` 都认、不消解 `..`。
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
    let buf = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let sink = Arc::clone(&buf);
    vm.set_output(move |s| sink.lock().unwrap().push(s.to_string()));
    let idx = Vm::find(&unit, "main::main").expect("cannot find the entry point");
    let out = vm
        .run(&unit, idx, Vec::new())
        .unwrap_or_else(|e| panic!("the run failed: {}", e.message));
    if matches!(out, rua::Value::Future(_)) {
        vm.await_value(&out)
            .unwrap_or_else(|e| panic!("the run failed: {}", e.message));
    }
    let out = buf.lock().unwrap().clone();
    out
}

/// 期望运行期报错，返回错误文案。
fn run_err(src: &str) -> String {
    let unit = unit_of(src);
    let mut vm = Vm::new();
    rua::std::install(&mut vm);
    vm.attach_unit(Arc::clone(&unit));
    let idx = Vm::find(&unit, "main::main").expect("cannot find the entry point");
    match vm.run(&unit, idx, Vec::new()) {
        Ok(_) => panic!("this one should fail"),
        Err(e) => e.message,
    }
}

/// 每个测试用自己的临时目录，别互相踩。
fn temp_dir(tag: &str) -> String {
    let n = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir()
        .join(format!("rua_io_ops_{tag}_{n}"))
        .to_string_lossy()
        // 脚本里写反斜杠要转义，统一成正斜杠（Windows 也认）
        .replace('\\', "/")
}

#[test]
fn mkdir_rename_remove_round_trip() {
    let base = temp_dir("round");
    let src = format!(
        r#"
use std::io;

fn main() {{
    io::mkdir("{base}/a/b");
    print(io::exists("{base}/a/b"));
    // 递归：父目录不存在也能一次建好；再建一次不算错
    io::mkdir("{base}/a/b");

    io::write_text("{base}/a/b/x.txt", "hi");
    print(io::read_text("{base}/a/b/x.txt"));

    io::rename("{base}/a/b/x.txt", "{base}/a/b/y.txt");
    print(io::exists("{base}/a/b/x.txt"));
    print(io::exists("{base}/a/b/y.txt"));

    io::remove("{base}/a/b/y.txt");
    print(io::exists("{base}/a/b/y.txt"));
    // 空目录也删得掉
    io::remove("{base}/a/b");
    print(io::exists("{base}/a/b"));
    print(io::exists("{base}/a"));
}}
"#
    );
    assert_eq!(run(&src), vec!["true", "hi", "false", "true", "false", "false", "true"]);
}

#[test]
fn removing_a_missing_path_raises() {
    let base = temp_dir("missing");
    let src = format!(
        r#"
use std::io;
fn main() {{ io::remove("{base}/nope.txt"); }}
"#
    );
    let e = run_err(&src);
    assert!(e.contains("not found"), "{e}");
}

#[test]
fn async_variants_match_the_blocking_ones() {
    let base = temp_dir("async");
    let src = format!(
        r#"
use std::io;

async fn main() {{
    await io::mkdir_async("{base}/d1/d2");
    await io::write_text_async("{base}/d1/d2/a.txt", "one");
    await io::rename_async("{base}/d1/d2/a.txt", "{base}/d1/d2/b.txt");
    print(await io::read_text_async("{base}/d1/d2/b.txt"));
    await io::remove_async("{base}/d1/d2/b.txt");
    print(await io::exists_async("{base}/d1/d2/b.txt"));
}}
"#
    );
    assert_eq!(run(&src), vec!["one", "false"]);
}

#[test]
fn rename_overwrites_an_existing_file() {
    // 三平台一致（ADR-084）：Unix 的 `rename(2)` 与 Windows 的
    // `MoveFileExW(MOVEFILE_REPLACE_EXISTING)` 都覆盖已存在的**文件**。
    // 这条曾经在文档里写成"Windows 不覆盖"，实测是错的。
    let base = temp_dir("overwrite");
    std::fs::create_dir_all(&base).expect("create the temp directory");
    let src = format!(
        r#"
use std::io;
fn main() {{
    io::write_text("{base}/a.txt", "A");
    io::write_text("{base}/b.txt", "B");
    io::rename("{base}/a.txt", "{base}/b.txt");
    print(io::read_text("{base}/b.txt"));
    print(io::exists("{base}/a.txt"));
}}
"#
    );
    assert_eq!(run(&src), vec!["A", "false"]);
}

#[test]
fn rename_refuses_an_existing_directory_target() {
    // 这条不判就会**随平台走**：`rename(2)` 允许把目标的空目录顶掉，
    // `MoveFileExW` 不允许。同一条脚本换个系统就少了一个目录 —— ADR-084 里
    // 让它一律报错，三平台给同一个答案。
    let base = temp_dir("rendir");
    let src = format!(
        r#"
use std::io;
fn main() {{
    io::mkdir("{base}/src/sub");
    io::mkdir("{base}/dst");
    io::rename("{base}/src", "{base}/dst");
}}
"#
    );
    let e = run_err(&src);
    assert!(e.contains("is a directory"), "{e}");
    assert!(std::path::Path::new(&format!("{base}/src/sub")).is_dir());
}

#[test]
fn read_text_drops_a_leading_utf8_bom() {
    // 记事本 / Excel 导出 / PowerShell `-Encoding utf8` 都会写 BOM。
    // 留着它，`starts_with("a")` 就是 false —— 而且只在 Windows 上出错。
    let base = temp_dir("bom");
    std::fs::create_dir_all(&base).expect("create the temp directory");
    let p = format!("{base}/bom.txt");
    let mut bytes = vec![0xEF, 0xBB, 0xBF];
    bytes.extend_from_slice("abc\n".as_bytes());
    std::fs::write(&p, bytes).expect("write the BOM file");

    let src = format!(
        r#"
use std::io;
fn main() {{
    let t = io::read_text("{p}") as string;
    print(to_string(t.len()));
    print(to_string(t.starts_with("a")));
    print(t.split_lines()[0]);
}}
"#
    );
    assert_eq!(run(&src), vec!["4", "true", "abc"]);
}

#[test]
fn path_handles_windows_drive_roots_the_same_everywhere() {
    // `path` 是纯字符串实现，所以这几条在三个平台上给**同一个**答案。
    // 以前 `parent("C:/a")` 给 `"C:"`，再 `join` 就成了 `C:x`（盘符相对路径）。
    let src = r#"
use std::path;

fn main() {
    print(path::parent("C:/a"));
    print(path::parent("C:/a/b"));
    print(path::file_name("C:/"));
    print(path::join("C:", "a"));
    print(path::join("C:/", "a"));
    print(path::is_absolute("C:/a"));
    print(path::is_absolute("C:foo"));
}
"#;
    assert_eq!(
        run(src),
        vec!["C:/", "C:/a", "None", "C:\\a", "C:/a", "true", "true"]
    );
}

#[test]
fn path_helpers_are_pure_string_ops() {
    let src = r#"
use std::path;

fn main() {
    print(path::join("a/b", "c.txt"));
    print(path::join("a/b/", "c.txt"));
    print(path::join("a", "abs/x"));
    print(path::file_name("a/b/c.txt"));
    print(path::parent("a/b/c.txt"));
    print(path::ext("a/b/c.tar.gz"));
    print(path::stem("a/b/c.tar.gz"));
    print(path::ext("a/noext"));
    print(path::stem("a/noext"));
    print(path::is_absolute("/a"));
    print(path::is_absolute("a/b"));
    // 反斜杠也当分隔符认（从 Windows 抄来的路径不该再踩一次）
    print(path::file_name("a\\b\\c.txt"));
    print(path::join("a\\b", "c"));
}
"#;
    assert_eq!(
        run(src),
        vec![
            "a/b/c.txt",
            "a/b/c.txt",
            "a/abs/x",
            "c.txt",
            "a/b",
            "gz",
            "c.tar",
            "None",
            "noext",
            "true",
            "false",
            "c.txt",
            "a\\b\\c",
        ]
    );
}
