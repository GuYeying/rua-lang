//! 闭包体融合（ADR-088）的基准：**每类元素单独跑一个进程**。
//!
//! 为什么分开跑：一批 20 万个元素会明显改变分配压力，混在一起量出来的数会互相污染
//! （实测混跑时句柄那条从 37 ns 涨到 69 ns，纯粹是同一进程里还躺着一批字符串）。
//! 所以按参数选一类：`cargo run --release --example bench_fusion -- string`。
//!
//! 每类都量两个：能融合的写法、以及只差一个 `+ 0` 从而回退的写法 —— 两者语义相同，
//! 差的只有"走不走批量内核"，所以这组差值就是融合的净收益。

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use rua::bridge::RuaHandle;
use rua::core::MemoryLoader;
use rua::{Compiler, ExternalSymbols, Value, Vm};

struct Counter {
    n: i64,
}

#[rua::handle]
impl Counter {
    fn new(n: i64) -> Counter {
        Counter { n }
    }

    fn get(&self) -> i64 {
        self.n
    }

    fn take(&mut self, d: i64) -> i64 {
        self.n -= d;
        self.n
    }
}

fn build(src: &str) -> (Arc<rua::Unit>, Vm) {
    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = ExternalSymbols::default();
    rua::std::declare(&mut ext);
    __rua_methods_Counter_declare(&mut ext);
    ext.declare_host_fn_full("new_counter", &[], Some("Counter"));
    ext.declare_host_fn_full("now_us", &[], Some("int"));
    let graph = rua::load_module_graph_with("main", &loader, &ext);
    let diags: Vec<String> = graph
        .modules
        .iter()
        .flat_map(|m| m.diagnostics.iter().map(|d| d.message.clone()))
        .collect();
    assert!(diags.is_empty(), "{diags:?}");

    let mut cc = Compiler::new(Box::new(loader));
    for h in rua::std::hosts() {
        cc = cc.with_host(h.name, h.params.len());
    }
    cc = cc.with_host("new_counter", 0);
    cc = cc.with_host("now_us", 0);
    cc = cc.with_hosts(__RUA_HOSTS_COUNTER);
    let unit = cc
        .with_type_methods(__RUA_METHODS_COUNTER)
        .with_externals(&ext)
        .compile_graph(&graph)
        .expect("compile");

    let mut vm = Vm::new();
    rua::std::install(&mut vm);
    __rua_methods_Counter(&mut vm);
    let shared = Rc::new(RefCell::new(Counter { n: 7 }));
    let give = Rc::clone(&shared);
    vm.register("new_counter", move |vm: &mut Vm, _args: &[Value]| {
        Ok(<Counter as RuaHandle>::share_rc(Rc::clone(&give), vm))
    });
    vm.attach_unit(Arc::clone(&unit));
    let t0 = std::time::Instant::now();
    vm.register("now_us", move |_vm: &mut Vm, _args: &[Value]| {
        Ok(Value::Int(t0.elapsed().as_micros() as i64))
    });
    (unit, vm)
}

fn main() {
    let which = std::env::args().nth(1).unwrap_or_else(|| "handle".to_string());
    let src = match which.as_str() {
        // 句柄：融合 / 回退 / 一趟多条调用
        "handle" => r#"
fn main() -> int {
    let REP = 10;
    let hs: array<Counter> = [];
    let j = 0;
    while j < 200000 { hs.push(new_counter()); j = j + 1; }

    hs.map(|h: Counter| -> int { h.get() });
    hs.map(|h: Counter| -> int { h.get() + 1 });
    hs.map(|h: Counter| -> int { h.take(0); h.get(); h.get() });

    let t = now_us();
    let r = 0;
    while r < REP { hs.map(|h: Counter| -> int { h.get() }); r = r + 1; }
    print((now_us() - t) / REP);

    let t = now_us();
    let r = 0;
    while r < REP { hs.map(|h: Counter| -> int { h.get() + 1 }); r = r + 1; }
    print((now_us() - t) / REP);

    let t = now_us();
    let r = 0;
    while r < REP { hs.map(|h: Counter| -> int { h.take(0); h.get(); h.get() }); r = r + 1; }
    print((now_us() - t) / REP);
    hs.len()
}
"#,
        // 字符串：`s.len()` 是宿主方法，融合；加个 `+ 0` 就回退
        "string" => r#"
fn main() -> int {
    let REP = 10;
    let ss: array<string> = [];
    let j = 0;
    while j < 200000 { ss.push("abcd"); j = j + 1; }

    ss.map(|s: string| -> int { s.len() });
    ss.map(|s: string| -> int { s.len() + 0 });

    let t = now_us();
    let r = 0;
    while r < REP { ss.map(|s: string| -> int { s.len() }); r = r + 1; }
    print((now_us() - t) / REP);

    let t = now_us();
    let r = 0;
    while r < REP { ss.map(|s: string| -> int { s.len() + 0 }); r = r + 1; }
    print((now_us() - t) / REP);
    ss.len()
}
"#,
        // int：`x.abs()` 是宿主方法，融合；`x + 1` 是纯算术，本来就没得融
        "int" => r#"
fn main() -> int {
    let REP = 10;
    let xs: array<int> = [];
    let j = 0;
    while j < 200000 { xs.push(0 - j); j = j + 1; }

    xs.map(|x: int| -> int { x.abs() });
    xs.map(|x: int| -> int { x.abs() + 0 });

    let t = now_us();
    let r = 0;
    while r < REP { xs.map(|x: int| -> int { x.abs() }); r = r + 1; }
    print((now_us() - t) / REP);

    let t = now_us();
    let r = 0;
    while r < REP { xs.map(|x: int| -> int { x.abs() + 0 }); r = r + 1; }
    print((now_us() - t) / REP);
    xs.len()
}
"#,
        // 捕获实参：`d` 在整批里不变，批量内核读一次
        "capture" => r#"
fn main() -> int {
    let REP = 10;
    let hs: array<Counter> = [];
    let j = 0;
    while j < 200000 { hs.push(new_counter()); j = j + 1; }

    let d = 1;
    hs.map(|h: Counter| -> int { h.take(d); h.get() });

    let t = now_us();
    let r = 0;
    while r < REP { hs.map(|h: Counter| -> int { h.take(d); h.get() }); r = r + 1; }
    print((now_us() - t) / REP);
    hs.len()
}
"#,
        // 字段读：`p.hp` 是一步字段读，整批只解析一次字段下标；`p.hp + 0` 回退。
        // 外加一条 `filter`（`p.alive`）—— 它和 `map` 共用同一个批量内核。
        "field" => r#"
struct P { hp: int, mp: int, alive: bool }

fn main() -> int {
    let REP = 10;
    let ps: array<P> = [];
    let j = 0;
    while j < 200000 {
        ps.push(P { hp: j, mp: 0, alive: true });
        j = j + 1;
    }

    ps.map(|p: P| -> int { p.hp });
    ps.map(|p: P| -> int { p.hp + 0 });
    ps.filter(|p: P| -> bool { p.alive });

    let t = now_us();
    let r = 0;
    while r < REP { ps.map(|p: P| -> int { p.hp }); r = r + 1; }
    print((now_us() - t) / REP);

    let t = now_us();
    let r = 0;
    while r < REP { ps.map(|p: P| -> int { p.hp + 0 }); r = r + 1; }
    print((now_us() - t) / REP);

    let t = now_us();
    let r = 0;
    while r < REP { ps.filter(|p: P| -> bool { p.alive }); r = r + 1; }
    print((now_us() - t) / REP);
    ps.len()
}
"#,
        // 列式数组（ADR-090）：同一份数据，行式 vs 列式，只差容器。
        // ① `to_column()` 之后再 `map`：整列连续读，一个对象都不用造。
        // ② 为了对照，同一句在行式数组上再跑一遍。
        "column" => r#"
struct P { hp: int, mp: int, alive: bool }

fn main() -> int {
    let REP = 10;
    let ps: array<P> = [];
    let j = 0;
    while j < 200000 {
        ps.push(P { hp: j, mp: 0, alive: true });
        j = j + 1;
    }
    let c: column<P> = ps.to_column();

    // 预热（也把融合计划算出来）
    ps.map(|p: P| -> int { p.hp });
    c.map(|p: P| -> int { p.hp });

    let t = now_us();
    let r = 0;
    while r < REP { c.map(|p: P| -> int { p.hp }); r = r + 1; }
    print((now_us() - t) / REP);

    let t = now_us();
    let r = 0;
    while r < REP { ps.map(|p: P| -> int { p.hp }); r = r + 1; }
    print((now_us() - t) / REP);

    // 读一行再读一个字段：列式在这一档更贵（要跨三列各取一格再拼对象）
    let t = now_us();
    let acc = 0;
    let r = 0;
    while r < REP {
        let i = 0;
        while i < 200000 { let p = c[i]; acc = acc + p.hp; i = i + 1; }
        r = r + 1;
    }
    print((now_us() - t) / REP);

    acc + c.len()
}
"#,
        // 列式就地更新（ADR-094）：`column.update(...)`。
        // 打印六个数（每趟 20 万行的微秒）：
        //   ① 列内核：无条件（`p.hp = p.hp - d`）
        //   ② 列内核：条件分支（`if p.hp > 0 { p.hp = p.hp - d }`，逐行判）
        //   ③ 列内核：短路 + 算术条件（`if p.hp > 0 && p.hp - d > 0`）
        //   ④ 列回退：嵌套 if → 逐行拼对象 + 解释 + 写回
        //   ⑤ 行式数组无条件（`for_each` 改共享对象，逐元素解释）
        //   ⑥ 行式数组带同一条 if
        "column_update" => r#"
struct P { hp: int, mp: int }

fn main() -> int {
    let REP = 10;
    let ps: array<P> = [];
    let j = 0;
    while j < 200000 {
        ps.push(P { hp: j, mp: 0 });
        j = j + 1;
    }
    let c: column<P> = ps.to_column();
    let d = 1;

    // 预热（把融合计划算出来）
    c.update(|p: P| { p.hp = p.hp - d });
    c.update(|p: P| { if p.hp > 0 { p.hp = p.hp - d; } });
    c.update(|p: P| { if p.hp > 0 && p.hp - d > 0 { p.hp = p.hp - d; } });
    c.update(|p: P| { if p.hp > 0 { if p.hp > 1 { p.hp = p.hp - d; } } });

    let t = now_us();
    let r = 0;
    while r < REP { c.update(|p: P| { p.hp = p.hp - d }); r = r + 1; }
    print((now_us() - t) / REP);

    let t = now_us();
    let r = 0;
    while r < REP { c.update(|p: P| { if p.hp > 0 { p.hp = p.hp - d; } }); r = r + 1; }
    print((now_us() - t) / REP);

    let t = now_us();
    let r = 0;
    while r < REP { c.update(|p: P| { if p.hp > 0 && p.hp - d > 0 { p.hp = p.hp - d; } }); r = r + 1; }
    print((now_us() - t) / REP);

    let t = now_us();
    let r = 0;
    while r < REP { c.update(|p: P| { if p.hp > 0 { if p.hp > 1 { p.hp = p.hp - d; } } }); r = r + 1; }
    print((now_us() - t) / REP);

    let t = now_us();
    let r = 0;
    while r < REP { ps.for_each(|p: P| { p.hp = p.hp - d; }); r = r + 1; }
    print((now_us() - t) / REP);

    let t = now_us();
    let r = 0;
    while r < REP { ps.for_each(|p: P| { if p.hp > 0 { p.hp = p.hp - d; } }); r = r + 1; }
    print((now_us() - t) / REP);

    c.len()
}
"#,
        // `sort_by` / `reduce`：键函数与折叠函数都是同一份取数
        "sortby" => r#"
struct P { hp: int }

fn main() -> int {
    let REP = 10;
    let ps: array<P> = [];
    let j = 0;
    while j < 200000 {
        ps.push(P { hp: (j * 7919) % 200000 });
        j = j + 1;
    }

    ps.sort_by(|p: P| -> int { p.hp });
    ps.sort_by(|p: P| -> int { p.hp + 0 });

    let t = now_us();
    let r = 0;
    while r < REP { ps.sort_by(|p: P| -> int { p.hp }); r = r + 1; }
    print((now_us() - t) / REP);

    let t = now_us();
    let r = 0;
    while r < REP { ps.sort_by(|p: P| -> int { p.hp + 0 }); r = r + 1; }
    print((now_us() - t) / REP);
    ps.len()
}
"#,
        "reduce" => r#"
fn main() -> int {
    let REP = 10;
    let xs: array<int> = [];
    let j = 0;
    while j < 200000 { xs.push(j); j = j + 1; }

    xs.reduce(0, |a: int, b: int| -> int { a + b });
    xs.reduce(0, |a: int, b: int| -> int { a + b * 1 });

    let t = now_us();
    let r = 0;
    while r < REP { xs.reduce(0, |a: int, b: int| -> int { a + b }); r = r + 1; }
    print((now_us() - t) / REP);

    let t = now_us();
    let r = 0;
    while r < REP { xs.reduce(0, |a: int, b: int| -> int { a + b * 1 }); r = r + 1; }
    print((now_us() - t) / REP);
    xs.len()
}
"#,
        // 内建方法分派本身值多少：同一形状的循环，一次只有算术、一次多一次 `xs.len()`。
        // 两个数之差就是"查方法 + 调用"那一层的成本（不含循环本身）。
        "dispatch" => r#"
fn main() -> int {
    let REP = 10;
    let xs: array<int> = [1, 2, 3];
    let d: dict<int, int> = #{1: 2};

    let t = now_us();
    let r = 0;
    let sink = 0;
    while r < REP {
        let i = 0;
        let acc = 0;
        while i < 200000 { acc = acc + 1; i = i + 1; }
        sink = sink + acc;
        r = r + 1;
    }
    print((now_us() - t) / REP);

    let t = now_us();
    let r = 0;
    while r < REP {
        let i = 0;
        let acc = 0;
        while i < 200000 { acc = acc + xs.len(); i = i + 1; }
        sink = sink + acc;
        r = r + 1;
    }
    print((now_us() - t) / REP);

    let t = now_us();
    let r = 0;
    while r < REP {
        let i = 0;
        let acc = 0;
        while i < 200000 { acc = acc + d.len(); i = i + 1; }
        sink = sink + acc;
        r = r + 1;
    }
    print((now_us() - t) / REP);
    sink
}
"#,
        // 宿主函数调用本身：`now_us()` 是宿主注册的，一进一出就是一次 `call_host`。
        // 这一条不涉及融合，量的是"脚本调宿主"的固定开销（参数 Vec、按名字查表）。
        "hostcall" => r#"
fn main() -> int {
    let REP = 10;
    let d = now_us();
    let d = 0;

    let t = now_us();
    let r = 0;
    while r < REP {
        let i = 0;
        let acc = 0;
        while i < 200000 { acc = acc + now_us(); i = i + 1; }
        d = d + acc;
        r = r + 1;
    }
    print((now_us() - t) / REP);
    d
}
"#,
        other => {
            eprintln!("usage: bench_fusion [handle|string|int|capture|field|column|column_update|sortby|reduce|dispatch|hostcall] (got {other})");
            return;
        }
    };

    let (unit, mut vm) = build(src);
    let out = vm.call(&unit, "main::main").expect("run");
    println!(
        "{} out={} fused_runs={}",
        which,
        vm.display_value(&out),
        vm.fused_runs
    );
}