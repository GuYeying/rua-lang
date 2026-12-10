//! 装配与跨线程通道的成本探测（`bench/README.md`「2026-12-08 ECS 多线程」）。
//!
//! 这一组**不打断言**，只打数字 —— 三个数决定"并行值不值"：
//! 装配一个 `Vm` 多少钱、`Wire` 拷贝一元素多少钱、一次 `spawn`+`join` 的固定
//! 开销是多少。把它们写进文档就没人重测了，所以留成可跑的探测。
//!
//! ```text
//! cargo test --release -p rua --test probe_costs -- --ignored --nocapture
//! ```
//!
//! **必须 `--release`**：debug 下 `std::install` 要 144 µs，release 19 µs，
//! 差 7 倍 —— 拿 debug 的数会得出"装配比整个任务还贵"的错误结论。

use std::time::Instant;

#[test]
#[ignore = "benchmark probe: prints numbers, asserts nothing; run with --ignored --nocapture"]
fn probe_assembly_costs() {
    let n = 2000;

    let t = Instant::now();
    for _ in 0..n {
        let _ = rua::Vm::new();
    }
    let bare = t.elapsed();

    let t = Instant::now();
    for _ in 0..n {
        let mut vm = rua::Vm::new();
        rua::std::install(&mut vm);
    }
    let full = t.elapsed();

    let mut vm = rua::Vm::new();
    rua::std::install(&mut vm);
    let v = rua::Value::Int(42);
    let t = Instant::now();
    for _ in 0..n * 5 {
        let w = vm.to_wire(&v).unwrap();
        let _ = vm.from_wire(&w).unwrap();
    }
    let wire = t.elapsed();

    let mut vm = rua::Vm::new();
    rua::std::install(&mut vm);
    let arr = vm.host_array(vec![rua::Value::Int(1), rua::Value::Int(2)]);
    let t = Instant::now();
    for _ in 0..n {
        let w = vm.to_wire(&arr).unwrap();
        let _ = vm.from_wire(&w).unwrap();
    }
    let arr_wire = t.elapsed();

    // ECS 的真实形状：一帧的组件数据是一个大扁平数组
    for size in [1_000usize, 8_000] {
        let items: Vec<rua::Value> = (0..size).map(|i| rua::Value::Float(i as f64)).collect();
        let big = vm.host_array(items);
        let reps = if size > 2_000 { 20 } else { 100 };
        let t = Instant::now();
        for _ in 0..reps {
            let w = vm.to_wire(&big).unwrap();
            let _ = vm.from_wire(&w).unwrap();
        }
        let e = t.elapsed();
        println!(
            "Wire round trip of {size} elements  {:>8.2} µs  ({:.1} ns/element)",
            e.as_secs_f64() * 1e6 / reps as f64,
            e.as_secs_f64() * 1e9 / (reps * size) as f64
        );
    }

    let t = Instant::now();
    for _ in 0..n {
        let _ = std::thread::available_parallelism();
    }
    let par = t.elapsed();

    println!("--- per op ({} times) ---", n);
    println!("available_parallelism()   {:>8.2} µs", par.as_secs_f64() * 1e6 / n as f64);
    println!("Vm::new()                  {:>8.2} µs", bare.as_secs_f64() * 1e6 / n as f64);
    println!("Vm::new() + std::install   {:>8.2} µs", full.as_secs_f64() * 1e6 / n as f64);
    println!("install half               {:>8.2} µs", (full.as_secs_f64() - bare.as_secs_f64()) * 1e6 / n as f64);
    println!("Wire scalar round trip (x5) {:>8.2} µs", wire.as_secs_f64() * 1e6 / (n * 5) as f64);
    println!("Wire two-element array     {:>8.2} µs", arr_wire.as_secs_f64() * 1e6 / n as f64);
}
