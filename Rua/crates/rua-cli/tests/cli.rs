//! `rua` 命令本身的行为（ADR-083）：脚本参数、退出码、stdin。
//!
//! 这一组必须**真的开一个进程**：前两组测的是 VM 的接缝，而这里测的是
//! `rua run` 有没有把那些接缝接上 —— 参数有没有被 CLI 吃掉、`main` 的
//! 返回值有没有交还给 shell。这些在库层看不到。

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

/// 一个临时目录里的脚本，用完不删（临时目录本来就是一次性的）。
fn script(tag: &str, src: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rua_cli_{tag}_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create a temp directory");
    let path = dir.join("main.rua");
    std::fs::write(&path, src).expect("write the script");
    path
}

fn rua(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_rua"))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("start rua")
}

fn code(out: &std::process::Output) -> i32 {
    out.status.code().expect("the process must die by a signal to count as abnormal")
}

#[test]
fn run_hands_script_args_over_and_returns_mains_value() {
    let path = script(
        "args",
        r#"
use std::env;
use std::string;

fn main() -> int {
    print(string::join(env::args(), "|"));
    return 5;
}"#,
    );
    let out = rua(&[
        "run",
        path.to_str().unwrap(),
        "--",
        "alpha",
        "beta gamma",
    ]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("alpha|beta gamma"),
        "arguments after `--` must reach the script verbatim (spaces included): {stdout:?}"
    );
    assert_eq!(code(&out), 5, "the value returned by `fn main() -> int` is the exit code");
}

#[test]
fn run_keeps_extra_positional_args_even_without_the_separator() {
    // 不写 `--` 也得管用：大多数人不会记得加。
    let path = script(
        "plain",
        r#"
use std::env;
use std::string;

fn main() -> int {
    print(string::join(env::args(), ","));
    return 0;
}"#,
    );
    let out = rua(&["run", path.to_str().unwrap(), "x", "y"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("x,y"), "{stdout:?}");
    assert_eq!(code(&out), 0);
}

#[test]
fn process_exit_becomes_the_process_status() {
    let path = script(
        "exit",
        r#"
use std::process;

fn main() -> int {
    process::exit(7);
    print("must not appear");
    return 0;
}"#,
    );
    let out = rua(&["run", path.to_str().unwrap()]);
    assert_eq!(code(&out), 7);
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains("must not appear"),
        "statements after `exit` must not run"
    );
}

#[test]
fn stdin_is_readable_line_by_line_and_all_at_once() {
    let path = script(
        "stdin",
        r#"
use std::io;

fn main() -> int {
    match io::read_line() {
        None => print("L:<eof>"),
        l => print("L:" + l),
    }
    print("R:" + io::read_all());
    return 0;
}"#,
    );
    let mut child = Command::new(env!("CARGO_BIN_EXE_rua"))
        .args(["run", path.to_str().unwrap()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("start rua");
    child
        .stdin
        .as_mut()
        .expect("obtain stdin")
        .write_all(b"one\ntwo\nthree\n")
        .expect("feed input");
    let out = child.wait_with_output().expect("wait for rua");
    let stdout = String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n");
    assert!(stdout.contains("L:one"), "the first line must get through: {stdout:?}");
    assert!(
        stdout.contains("R:two\nthree\n"),
        "the rest must be read to the end with the trailing `\\n` kept: {stdout:?}"
    );
    assert_eq!(code(&out), 0);
}

#[test]
fn a_cli_lookalike_name_goes_to_the_script_only_after_the_separator() {
    // `--time` 是 CLI 自己的开关；要把它交给脚本，必须写在 `--` 之后。
    // 这条口径写进了 `--help` / README / ADR-083，锁一下免得以后漂。
    let path = script(
        "lookalike",
        r#"
use std::env;
use std::string;

fn main() -> int {
    print(string::join(env::args(), ","));
    return 0;
}"#,
    );
    let out = rua(&["run", path.to_str().unwrap(), "--", "--time"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("--time"), "anything after `--` belongs to the script: {stdout:?}");
}

#[test]
fn script_path_is_absolute_so_resources_follow_the_script() {
    // 从任何目录调用，`env::script_path()` 都要指到那个 .rua 的绝对路径 ——
    // 脚本靠它找自己旁边的数据文件。
    let path = script(
        "spath",
        r#"
use std::env;

fn main() -> int {
    match env::script_path() {
        None => {
            print("none");
            return 1;
        }
        p => {
            print(p);
            return 0;
        }
    }
}"#,
    );
    let out = rua(&["run", path.to_str().unwrap()]);
    let printed = String::from_utf8_lossy(&out.stdout).trim().to_string();
    assert_eq!(code(&out), 0, "must not take the None branch: {printed:?}");
    assert!(
        std::path::Path::new(&printed).is_absolute(),
        "must be an absolute path: {printed:?}"
    );
    assert!(
        printed.replace('\\', "/").ends_with("main.rua"),
        "must point at the script itself: {printed:?}"
    );
}

#[test]
fn check_still_refuses_extra_positional_args() {
    // `check` / `disasm` / `export` 是"处理一个文件"的命令，多给一个是打错字。
    let path = script(
        "check",
        r#"
fn main() -> int {
    return 0;
}"#,
    );
    let out = rua(&["check", path.to_str().unwrap(), "typo"]);
    assert_eq!(code(&out), 2);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("unexpected argument"), "{stderr:?}");
}

#[test]
fn bench_warms_up_with_the_standard_library_installed() {
    // 预热轮以前只 `Vm::new()`、不 `install`，于是**任何用 `std` 的脚本**
    // 都在这里报"宿主函数没注册" —— 看起来像脚本写错了，实际是量不了。
    // `thread::spawn` 是最狠的一刀：它连宿主注册和池都要有。
    let path = script(
        "bench_std",
        r#"
use std::thread;

fn tiny(x: int) -> int {
    return x + 1;
}

fn main(n: int) -> int {
    let h = thread::spawn(tiny, [n]);
    return thread::join(h) as int;
}
"#,
    );
    let out = rua(&[
        "bench",
        path.to_str().unwrap(),
        "--n",
        "3",
        "--iters",
        "2",
    ]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(code(&out), 0, "bench should pass, stderr: {stderr}");
    assert!(!stderr.contains("not registered"), "the warm-up round did not install the standard library: {stderr}");
}
