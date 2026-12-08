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
    std::fs::create_dir_all(&dir).expect("建临时目录");
    let path = dir.join("main.rua");
    std::fs::write(&path, src).expect("写脚本");
    path
}

fn rua(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_rua"))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("启动 rua")
}

fn code(out: &std::process::Output) -> i32 {
    out.status.code().expect("进程要被信号杀掉才算异常")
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
        "`--` 之后要原样进脚本（含带空格的参数）：{stdout:?}"
    );
    assert_eq!(code(&out), 5, "`fn main() -> int` 的返回值就是退出码");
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
    print("之后不该出现");
    return 0;
}"#,
    );
    let out = rua(&["run", path.to_str().unwrap()]);
    assert_eq!(code(&out), 7);
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains("之后不该出现"),
        "`exit` 之后的语句不该执行"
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
        .expect("启动 rua");
    child
        .stdin
        .as_mut()
        .expect("拿到 stdin")
        .write_all(b"one\ntwo\nthree\n")
        .expect("喂输入");
    let out = child.wait_with_output().expect("等 rua");
    let stdout = String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n");
    assert!(stdout.contains("L:one"), "第一行要给出去：{stdout:?}");
    assert!(
        stdout.contains("R:two\nthree\n"),
        "剩下的要一次读到底，行尾的 `\\n` 要留着：{stdout:?}"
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
    assert!(stdout.contains("--time"), "`--` 之后要归脚本：{stdout:?}");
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
    assert_eq!(code(&out), 0, "不该走 None 分支：{printed:?}");
    assert!(
        std::path::Path::new(&printed).is_absolute(),
        "要给绝对路径：{printed:?}"
    );
    assert!(
        printed.replace('\\', "/").ends_with("main.rua"),
        "要指到脚本本身：{printed:?}"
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
    assert!(stderr.contains("多余的参数"), "{stderr:?}");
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
    assert_eq!(code(&out), 0, "bench 该跑通，stderr: {stderr}");
    assert!(!stderr.contains("没有注册"), "预热轮没装标准库：{stderr}");
}
