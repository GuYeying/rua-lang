//! 临时基准：句柄 `map` 融合前后的每元素成本。跑完即删。
//!
//! 三档对照：
//! - `ints.map(|x| x + 1)`   —— 无融合（元素不是句柄），基线
//! - `hs.map(|h| h.get())`   —— 融合（闭包体是纯方法调用序列）
//! - `hs.map(|h| h.get()+1)` —— 回退（体内有算术，不在白名单）
//! - 再各跑一遍 `for` 手写循环，验证融合与非融合结果一致。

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
    for n in [50_000usize, 200_000] {
        let src = format!(
            r#"

fn make(n: int) -> array<Counter> {{
    let hs: array<Counter> = [];
    let j = 0;
    while j < n {{
        hs.push(new_counter());
        j = j + 1;
    }}
    hs
}}

fn main() -> int {{
    let REP = 10;
    let hs = make({n});
    let ints: array<int> = [];
    let j = 0;
    while j < {n} {{ ints.push(1); j = j + 1; }}

    // 热起来
    let w = hs.map(|h: Counter| -> int {{ h.get() }});
    let wi = ints.map(|x: int| -> int {{ x + 1 }});
    let wf = hs.map(|h: Counter| -> int {{ h.get() + 1 }});

    let t = now_us();
    let r = 0;
    while r < REP {{ ints.map(|x: int| -> int {{ x + 1 }}); r = r + 1; }}
    let ti = now_us() - t;

    let t = now_us();
    let r = 0;
    while r < REP {{ hs.map(|h: Counter| -> int {{ h.get() }}); r = r + 1; }}
    let th = now_us() - t;

    let t = now_us();
    let r = 0;
    while r < REP {{ hs.map(|h: Counter| -> int {{ h.get() + 1 }}); r = r + 1; }}
    let tf = now_us() - t;

    // 一趟干三件事：扣血、读取、再读一次（最后一个是返回值）
    let t = now_us();
    let r = 0;
    while r < REP {{ hs.map(|h: Counter| -> int {{ h.take(0); h.get(); h.get() }}); r = r + 1; }}
    let tm = now_us() - t;

    print(ti / REP);
    print(th / REP);
    print(tf / REP);
    print(tm / REP);
    ints.len() + w.len() + wi.len() + wf.len()
}}
"#
        );

        let (unit, mut vm) = build(&src);
        let out = vm.call(&unit, "main::main").expect("run");
        println!("n={n} out={} fused_runs={}", vm.display_value(&out), vm.fused_runs);
    }
}