//! 语义危险点对拍（ADR-064）：把每个"codegen 自己实现了一遍"的语义塞进**会被
//! 编成机器码的循环体**，解释器与 AOT 产物逐字比 stdout / 抛不抛错 / 错误文案。
//!
//! 为什么要单独一张表：`examples/` 那 12 个样例是"语言功能演示"，它们不专门去踩
//! 快路径的边界。而 AOT 静默算错的唯一来源就是这些边界 ——
//!
//! - 单态快路径（`Add`/`Sub`/`Mul`、六个比较、`JumpIf` 真值、字段读）**不再跑
//!   运行期 tag 检查**，前提是"槽里一定是那个类型"这条契约成立；
//! - 整数溢出、负数除法/取余、移位、`int` 与 `float` 的**精度边界**比较、
//!   `NaN` / `-0.0` 的浮点比较、调用约定（0 参、递归、结果槽）都是契约的边缘。
//!
//! **案例必须写在 `probe` 里而不是 `main` 里**：`main` 通常不在支持面（内联占比
//! 不够），塞在 `main` 里等于只测了解释器。每条案例都断言"真的编了函数"，
//! 否则这条测试会悄悄退化成 runner + 解释器。

use std::process::Command;

use rua::core::MemoryLoader;
use rua::{Compiler, Vm};

/// `(名字, 源码)`。每条都必须：`probe` 进支持面、`main` 只调用它。
const HAZARDS: &[(&str, &str)] = &[
    (
        "int_overflow_add",
        r#"
fn probe(n: int) -> int {
    let acc: int = 0;
    let i = 0;
    while i < n {
        acc = acc + 4611686018427387904;
        i = i + 1;
    }
    return acc;
}
fn main() { print(probe(4)); }
"#,
    ),
    (
        "int_overflow_mul",
        r#"
fn probe(n: int) -> int {
    let acc: int = 0;
    let i = 0;
    while i < n {
        acc = acc + 4611686018427387904 * 4;
        i = i + 1;
    }
    return acc;
}
fn main() { print(probe(2)); }
"#,
    ),
    (
        "neg_div_mod",
        r#"
fn probe(n: int) -> int {
    let acc: int = 0;
    let i = 0;
    while i < n {
        acc = acc + (-7) / 2 + (-7) % 3 + 7 % (-3);
        i = i + 1;
    }
    return acc;
}
fn main() { print(probe(3)); }
"#,
    ),
    (
        "shifts",
        r#"
fn probe(n: int) -> int {
    let acc: int = 0;
    let i = 0;
    while i < n {
        acc = acc + ((1 << 62) >> 60) + ((-1) >> 1);
        i = i + 1;
    }
    return acc;
}
fn main() { print(probe(3)); }
"#,
    ),
    // 2^53+1 转成 f64 会变成 2^53：走单态快路径时若先转 float 再比，
    // 结果与解释器"按数值精确比"不同 —— 这类差异不会抛错，只会算反。
    (
        "int_float_cmp_edge",
        r#"
fn probe(n: int) -> int {
    let big: int = 9007199254740993;
    let acc: int = 0;
    let i = 0;
    while i < n {
        if big > 9007199254740992.0 { acc = acc + 1; }
        if big == 9007199254740992.0 { acc = acc + 10; }
        i = i + 1;
    }
    return acc;
}
fn main() { print(probe(2)); }
"#,
    ),
    (
        "float_nan",
        r#"
fn probe(n: int) -> int {
    let z: float = 0.0;
    let nan: float = z / z;
    let acc: int = 0;
    let i = 0;
    while i < n {
        if nan == nan { acc = acc + 1; }
        if nan != nan { acc = acc + 10; }
        if nan < 1.0 { acc = acc + 100; }
        if nan > 1.0 { acc = acc + 1000; }
        i = i + 1;
    }
    return acc;
}
fn main() { print(probe(2)); }
"#,
    ),
    (
        "neg_zero",
        r#"
fn probe(n: int) -> int {
    let z: float = 0.0;
    let nz: float = -z;
    let acc: int = 0;
    let i = 0;
    while i < n {
        if nz == z { acc = acc + 1; }
        if nz < z { acc = acc + 10; }
        if nz >= z { acc = acc + 100; }
        i = i + 1;
    }
    return acc;
}
fn main() { print(probe(2)); }
"#,
    ),
    (
        "mixed_arith",
        r#"
fn probe(n: int) -> float {
    let x: float = 1.5;
    let i = 0;
    while i < n {
        x = x + 1;
        x = x * 2;
        i = i + 1;
    }
    return x;
}
fn main() { print(probe(6)); print(1 + 1.5); }
"#,
    ),
    (
        "zero_arg_call",
        r#"
fn zero() -> int {
    return 7;
}
fn probe(n: int) -> int {
    let acc: int = 0;
    let i = 0;
    while i < n {
        acc = acc + zero();
        i = i + 1;
    }
    return acc;
}
fn main() { print(probe(5)); }
"#,
    ),
    (
        "recursion",
        r#"
fn r(k: int) -> int {
    if k < 3 { return r(k + 1) + 1; }
    return 0;
}
fn probe(n: int) -> int {
    let acc: int = 0;
    let i = 0;
    while i < n {
        acc = acc + r(0);
        i = i + 1;
    }
    return acc;
}
fn main() { print(probe(4)); }
"#,
    ),
    // 错误路径：除零在**编译过的函数体里**发生，文案必须一致。
    (
        "div_zero_in_machine_code",
        r#"
fn probe(n: int) -> int {
    let acc: int = 0;
    let i = 0;
    while i <= n {
        acc = 100 / (n - i);
        i = i + 1;
    }
    return acc;
}
fn main() { print(probe(3)); }
"#,
    ),
];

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
    let d = std::env::temp_dir().join(format!("rua-hz-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&d).expect("cannot create the temp directory");
    d
}

#[test]
#[ignore = "each case links once (about ten seconds)"]
fn aot_matches_the_interpreter_on_semantic_hazards() {
    let mut compared = 0usize;
    for (name, src) in HAZARDS {
        let unit = try_unit_of(src).unwrap_or_else(|e| panic!("[{name}] compilation failed: {e}"));
        let (want, want_err) = run_interp(&unit);

        let bytes = rua::bytecode::image::encode(&unit);
        let dir = temp_dir(name);
        let exe = dir.join(format!("app{}", std::env::consts::EXE_SUFFIX));
        let rep = rua_aot::build_image(&bytes, &exe, &rua_aot::Options::default())
            .unwrap_or_else(|e| panic!("[{name}] AOT build failed: {e}"));
        // 这一条是这张表的命门：`probe` 没进机器码，测的就只是解释器。
        assert!(
            rep.n >= 1,
            "[{name}] no function reached machine code, so this case only tests the interpreter: {:?}",
            rep.skipped
        );

        let out = Command::new(&exe)
            .env("RUA_AOT_TRACE", "1")
            .output()
            .expect("cannot run the AOT artifact");
        let got = String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n");
        let errtxt = String::from_utf8_lossy(&out.stderr).replace("\r\n", "\n");

        assert_eq!(
            got.trim_end(),
            want.trim_end(),
            "[{name}] output differs\nAOT: {got:?}\ninterpreter: {want:?}\ninterpreter error: {want_err:?}\nartifact stderr: {errtxt}"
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

        compared += 1;
        let _ = std::fs::remove_dir_all(dir);
    }
    eprintln!("all {compared} hazard cases agree");
}
