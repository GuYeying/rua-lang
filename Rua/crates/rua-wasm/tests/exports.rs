//! 导出面自测。跑在宿主上（不是 wasm），验的是这个 crate 自己的装配顺序：
//! `MemoryLoader` → `StdLoader` → `std::declare` → `Compiler` → `Vm::install`，
//! 以及输出缓冲的隔离。
//!
//! wasm 里跑的行为由 `test.mjs` 覆盖（那边是 node + 真 wasm 二进制，和原生
//! 逐条对拍）；这里只是让 `cargo test` 也能拦住"装配顺序被改坏"。
//!
//! 注意：`rua_run` 用 `thread_local` 缓冲，各测试线程互不干扰，可以并行跑。
#![cfg(feature = "source")]

use rua_wasm::{rua_alloc, rua_out_len, rua_out_ptr, rua_run};

fn run(src: &str) -> (i32, String) {
    let p = rua_alloc(src.len());
    // SAFETY: `rua_alloc` 刚返回一块至少 `src.len()` 字节的可写缓冲，
    // 两块内存不重叠。
    unsafe { std::ptr::copy_nonoverlapping(src.as_ptr(), p, src.len()) };
    let code = rua_run(src.len());
    let n = rua_out_len();
    // SAFETY: `rua_out_ptr` / `rua_out_len` 指向同一个 `Vec`；`rua_run` 已返回，
    // 这个线程上没有人再写它。
    let out = unsafe { std::slice::from_raw_parts(rua_out_ptr(), n) };
    (code, String::from_utf8_lossy(out).to_string())
}

#[test]
fn prints_and_returns_zero() {
    let (code, out) = run("fn main() {\n  print(\"hi\");\n}\n");
    assert_eq!(code, 0);
    assert_eq!(out, "hi\n");
}

#[test]
fn main_return_value_becomes_the_exit_code() {
    let (code, _) = run("fn main() -> int {\n  return 7;\n}\n");
    assert_eq!(code, 7);
}

#[test]
fn std_is_available() {
    let (code, out) = run("use std::math;\n\nfn main() {\n  print(math::sqrt(16.0));\n}\n");
    assert_eq!(code, 0);
    assert_eq!(out, "4\n");
}

#[test]
fn a_second_run_does_not_carry_the_first_output() {
    run("fn main() {\n  print(\"first\");\n}\n");
    let (_, out) = run("fn main() {\n  print(\"second\");\n}\n");
    assert_eq!(out, "second\n");
}

#[test]
fn a_syntax_error_reports_and_does_not_succeed() {
    let (code, out) = run("fn main() {\n  let = ;\n}\n");
    assert_ne!(code, 0);
    assert!(out.starts_with("error: "), "output was {out:?}");
}

#[test]
fn a_runtime_error_reports_and_does_not_succeed() {
    let (code, out) = run("fn main() {\n  let a = [1];\n  print(a[5]);\n}\n");
    assert_ne!(code, 0);
    assert!(out.contains("out of bounds"), "output was {out:?}");
}
