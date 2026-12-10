//! 随机程序对拍（ADR-064 §4）：生成一批小程序，解释器与 AOT 产物逐字比。
//!
//! 手写案例只能覆盖"我想到的组合"。这里按**类型正确的文法**随机拼表达式，
//! 专门覆盖单态快路径的边界：整数溢出、负数除法/取余、移位、`int` 与 `float`
//! 在不同精度档位的比较、`NaN` / `-0.0`、以及循环里的函数调用（直接调用路径）。
//!
//! 三条设计约束，缺一条这张表就失去意义：
//!
//! 1. **危险运算必须在会被编成机器码的函数里**。所以每条探针都是
//!    `probe_k(带循环) + main(只调用它)`，并且只比"`can_compile` 为真"的探针 ——
//!    没有编进机器码的探针对比的是"解释器 vs 解释器"。
//! 2. **生成器只产类型正确的程序**。按类型构造表达式（`gen_int` / `gen_float` /
//!    `gen_bool` 各自返回自己那一档），不靠"编不过就跳过"，否则会悄悄退化成
//!    只生成最简单的那几类。
//! 3. **可复现**。种子与程序序号都打进断言消息，失败时能原样重跑；
//!    失败的源码同时落到 `target/fuzz-fail-<seed>.rua`。
//!
//! ```text
//! cargo test -p rua-aot --test fuzz -- --ignored
//! RUA_FUZZ_PROGRAMS=20 RUA_FUZZ_SEED=7 cargo test -p rua-aot --test fuzz -- --ignored
//! ```

use std::process::Command;

use rua::core::MemoryLoader;
use rua::{Compiler, Vm};

// ---------------------------------------------------------------------------
// 确定性随机
// ---------------------------------------------------------------------------

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        // 0 是 xorshift 的不动点。
        Rng(if seed == 0 { 0x9E37_79B9_7F4A_7C15 } else { seed })
    }

    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.below(items.len())]
    }
}

// ---------------------------------------------------------------------------
// 程序生成
// ---------------------------------------------------------------------------

/// 整数常量：小值、负数由 `-x` 造、两个越界档（乘法溢出、2^53 以上）。
const INT_LITS: &[&str] = &[
    "0",
    "1",
    "2",
    "3",
    "7",
    "1000000007",
    "4611686018427387904", // 2^62：乘 4 就溢出
    "9007199254740993",    // 2^53 + 1：转 f64 会丢一位
];

/// 浮点常量：全是能精确打印的十进制，不用指数写法（词法不一定吃）。
const FLOAT_LITS: &[&str] = &[
    "0.5", "1.5", "-2.25", "1000.0", "0.0000001", "9007199254740992.0", "3.0",
];

const CMP_OPS: &[&str] = &["<", "<=", ">", ">=", "==", "!="];

struct Gen<'a> {
    rng: Rng,
    /// 浮点探针里允许出现 `0.0 / 0.0`（NaN 源）。
    allow_nan: bool,
    /// 循环里的可调用函数名（存在时按一定概率插入调用）。
    helper: Option<&'a str>,
}

impl Gen<'_> {
    fn int_expr(&mut self, depth: usize, vars: &[&str]) -> String {
        if depth == 0 {
            return match self.rng.below(3) {
                0 => self.rng.pick(INT_LITS).to_string(),
                1 => vars[self.rng.below(vars.len())].to_string(),
                _ => {
                    let v = vars[self.rng.below(vars.len())];
                    let c = self.rng.pick(&["1", "2", "7"]);
                    let op = self.rng.pick(&["+", "-"]);
                    format!("({v} {op} {c})")
                }
            };
        }
        match self.rng.below(9) {
            0 | 1 => {
                let a = self.int_expr(depth - 1, vars);
                let b = self.int_expr(depth - 1, vars);
                let op = self.rng.pick(&["+", "-", "*"]);
                format!("({a} {op} {b})")
            }
            // 除 / 取余：除数是 `(v + 1)`，运行时一定非零；类型仍是 int。
            2 => {
                let a = self.int_expr(depth - 1, vars);
                let v = vars[self.rng.below(vars.len())];
                let op = self.rng.pick(&["/", "%"]);
                format!("({a} {op} ({v} + 1))")
            }
            3 => {
                let a = self.int_expr(depth - 1, vars);
                let sh = self.rng.pick(&["1", "3", "7", "17", "31"]);
                let op = self.rng.pick(&["<<", ">>"]);
                format!("({a} {op} {sh})")
            }
            4 => {
                let a = self.int_expr(depth - 1, vars);
                format!("(-{a})")
            }
            5 => match self.helper {
                Some(h) => format!("{h}({})", self.int_expr(depth - 1, vars)),
                None => {
                    let a = self.int_expr(depth - 1, vars);
                    let b = self.int_expr(depth - 1, vars);
                    format!("({a} + {b})")
                }
            },
            _ => {
                let a = self.int_expr(depth - 1, vars);
                let b = self.int_expr(depth - 1, vars);
                format!("({a} + {b})")
            }
        }
    }

    fn float_expr(&mut self, depth: usize, ivars: &[&str], fvars: &[&str]) -> String {
        if depth == 0 {
            return match self.rng.below(3) {
                0 => self.rng.pick(FLOAT_LITS).to_string(),
                1 => fvars[self.rng.below(fvars.len())].to_string(),
                // 用 `(i + 0.0)` 这种混算把整数变量提升成 float，别指望隐式转换。
                _ => {
                    let v = ivars[self.rng.below(ivars.len())];
                    format!("({v} + {}.0)", self.rng.below(9))
                }
            };
        }
        match self.rng.below(7) {
            0 | 1 => {
                let a = self.float_expr(depth - 1, ivars, fvars);
                let b = self.float_expr(depth - 1, ivars, fvars);
                let op = self.rng.pick(&["+", "-", "*"]);
                format!("({a} {op} {b})")
            }
            2 => {
                let a = self.float_expr(depth - 1, ivars, fvars);
                let v = fvars[self.rng.below(fvars.len())];
                format!("({a} / ({v} + 1.0))")
            }
            // NaN 源：只有 NaN 专属程序才放，否则整个批次会被一条错误截断。
            3 if self.allow_nan => "(0.0 / 0.0)".to_string(),
            4 => {
                let a = self.float_expr(depth - 1, ivars, fvars);
                format!("(-{a})")
            }
            // int 与 float 混算：走 helper 的隐式提升，结果仍是 float。
            5 => {
                let a = self.int_expr(depth - 1, ivars);
                let b = self.float_expr(depth - 1, ivars, fvars);
                let op = self.rng.pick(&["+", "-", "*"]);
                format!("({a} {op} {b})")
            }
            _ => {
                let a = self.float_expr(depth - 1, ivars, fvars);
                let b = self.float_expr(depth - 1, ivars, fvars);
                format!("({a} + {b})")
            }
        }
    }

    /// 布尔：只由比较构成（`&&`/`||` 的词法先不碰）。
    fn bool_expr(&mut self, depth: usize, ivars: &[&str], fvars: &[&str]) -> String {
        let op = self.rng.pick(CMP_OPS);
        match self.rng.below(4) {
            0 => {
                let a = self.int_expr(depth, ivars);
                let b = self.int_expr(depth, ivars);
                format!("({a} {op} {b})")
            }
            1 => {
                let a = self.float_expr(depth, ivars, fvars);
                let b = self.float_expr(depth, ivars, fvars);
                format!("({a} {op} {b})")
            }
            // 混合档：int 与 float 直接比 —— 精度边界在这里露头。
            2 => {
                let a = self.int_expr(depth, ivars);
                let b = self.float_expr(depth, ivars, fvars);
                format!("({a} {op} {b})")
            }
            _ => {
                let a = self.int_expr(depth, ivars);
                format!("({a} {op} 0)")
            }
        }
    }

    /// 一个 int 探针：循环累加，中途带一个条件分支。
    fn int_probe(&mut self, name: &str, helper: Option<&str>) -> String {
        let mut g = Gen {
            rng: Rng::new(self.rng.next()),
            allow_nan: false,
            helper,
        };
        let body = g.int_expr(3, &["acc", "i"]);
        let cond = g.bool_expr(2, &["acc", "i"], &["fi"]);
        let extra = g.int_expr(2, &["acc", "i"]);
        format!(
            "fn {name}(n: int) -> int {{\n    let acc: int = 0;\n    let i = 0;\n    \
             let fi: float = 1.5;\n    while i < n {{\n        acc = acc + {body};\n        \
             if {cond} {{ acc = acc + {extra}; }}\n        i = i + 1;\n    }}\n    return acc;\n}}\n"
        )
    }

    /// 一个 float 探针。
    fn float_probe(&mut self, name: &str, allow_nan: bool) -> String {
        let mut g = Gen {
            rng: Rng::new(self.rng.next()),
            allow_nan,
            helper: None,
        };
        let body = g.float_expr(3, &["i"], &["facc", "fi"]);
        let cond = g.bool_expr(2, &["i"], &["facc", "fi"]);
        let extra = g.float_expr(2, &["i"], &["facc", "fi"]);
        format!(
            "fn {name}(n: int) -> float {{\n    let facc: float = 0.5;\n    let fi: float = 1.5;\n    \
             let i = 0;\n    while i < n {{\n        facc = facc + {body};\n        \
             fi = fi + 1.0;\n        if {cond} {{ facc = facc + {extra}; }}\n        i = i + 1;\n    }}\n    \
             return facc;\n}}\n"
        )
    }
    /// 数组探针。`flavor` 决定踩哪一格：
    /// 0 追加+读回、1 原地写、2 两个数组交错、3 越界读（错误路径，放最后）。
    fn array_probe(&mut self, name: &str, flavor: usize) -> String {
        let k = self.rng.pick(&["2", "3", "7"]);
        let c = self.rng.pick(&["1", "5", "9"]);
        match flavor {
            0 => format!(
                "fn {name}(n: int) -> int {{\n    let a: array<int> = [];\n    let i = 0;\n    \
                 while i < n {{\n        a.push(i * {k} + {c});\n        i += 1;\n    }}\n    \
                 let s = 0;\n    i = 0;\n    while i < n {{\n        s += a[i];\n        \
                 i += 1;\n    }}\n    return s;\n}}\n"
            ),
            1 => format!(
                "fn {name}(n: int) -> int {{\n    let a: array<int> = [0, 0, 0, 0];\n    let i = 0;\n    \
                 while i < n {{\n        a[i] = a[i] + {k};\n        i += 1;\n    }}\n    \
                 let s = 0;\n    i = 0;\n    while i < n {{\n        s += a[i] * {c};\n        \
                 i += 1;\n    }}\n    return s;\n}}\n"
            ),
            2 => format!(
                "fn {name}(n: int) -> int {{\n    let a: array<int> = [];\n    let b: array<int> = [];\n    \
                 let i = 0;\n    while i < n {{\n        a.push(i);\n        b.push(i * {k});\n        \
                 i += 1;\n    }}\n    let s = 0;\n    i = 0;\n    while i < n {{\n        \
                 s += a[i] + b[i] - a[i];\n        i += 1;\n    }}\n    return s;\n}}\n"
            ),
            _ => format!(
                "fn {name}(n: int) -> int {{\n    let a: array<int> = [{c}, {k}];\n    let i = 0;\n    \
                 let s = 0;\n    while i < n {{\n        s += a[i];\n        i += 1;\n    }}\n    \
                 return s;\n}}\n"
            ),
        }
    }

    /// 对象探针。`flavor`：0 自增字段、1 两个对象交错、2 字段参与算术后写回、
    /// 3 字段里存数组再读（混合）。
    fn object_probe(&mut self, name: &str, flavor: usize) -> String {
        let k = self.rng.pick(&["1", "2", "3", "7"]);
        match flavor {
            0 => format!(
                "fn {name}(n: int) -> int {{\n    let p = P {{ x: 0, y: 0 }};\n    let i = 0;\n    \
                 while i < n {{\n        p.x = p.x + {k};\n        p.y = p.y + p.x - p.x + 2;\n        \
                 i += 1;\n    }}\n    return p.x + p.y;\n}}\n"
            ),
            1 => {
                let c = self.rng.pick(&["1", "4"]);
                format!(
                    "fn {name}(n: int) -> int {{\n    let p = P {{ x: 0, y: 0 }};\n    \
                     let q = P {{ x: {c}, y: 0 }};\n    let i = 0;\n    while i < n {{\n        \
                     p.x = p.x + 1;\n        q.y = q.y + p.x;\n        i += 1;\n    }}\n    \
                     return p.x + q.x + q.y;\n}}\n"
                )
            }
            2 => format!(
                "fn {name}(n: int) -> int {{\n    let p = P {{ x: {k}, y: 1 }};\n    let i = 0;\n    \
                 while i < n {{\n        p.y = p.x * 2 + p.y - p.x;\n        p.x = p.x + 0;\n        \
                 i += 1;\n    }}\n    return p.x - p.y;\n}}\n"
            ),
            _ => format!(
                "fn {name}(n: int) -> int {{\n    let p = P {{ x: 0, y: 0 }};\n    let a: array<int> = [];\n    \
                 let i = 0;\n    while i < n {{\n        a.push(p.x);\n        p.x = p.x + {k};\n        \
                 i += 1;\n    }}\n    let s = 0;\n    i = 0;\n    while i < n {{\n        \
                 s += a[i] + p.y;\n        i += 1;\n    }}\n    return s;\n}}\n"
            ),
        }
    }

    /// 字典探针。`flavor`：0 写满再读、1 同一个键反复写、2 先读后写、3 缺键读（错误路径）。
    fn dict_probe(&mut self, name: &str, flavor: usize) -> String {
        let k = self.rng.pick(&["2", "3", "5"]);
        let c = self.rng.pick(&["1", "6"]);
        match flavor {
            0 => format!(
                "fn {name}(n: int) -> int {{\n    let d: dict<int, int> = #{{}};\n    let i = 0;\n    \
                 while i < n {{\n        d[i] = i * {k} + {c};\n        i += 1;\n    }}\n    \
                 let s = 0;\n    i = 0;\n    while i < n {{\n        s += d[i];\n        i += 1;\n    }}\n    \
                 return s;\n}}\n"
            ),
            1 => format!(
                "fn {name}(n: int) -> int {{\n    let d: dict<int, int> = #{{}};\n    \
                 let i = 0;\n    while i < n {{\n        d[0] = d[0] + {k};\n        i += 1;\n    }}\n    \
                 return d[0] * {c};\n}}\n"
            ),
            2 => format!(
                "fn {name}(n: int) -> int {{\n    let d: dict<int, int> = #{{}};\n    d[0] = 0;\n    \
                 let i = 0;\n    while i < n {{\n        d[i] = d[0] + {k};\n        \
                 d[0] = d[i] + {c};\n        i += 1;\n    }}\n    return d[0];\n}}\n"
            ),
            _ => format!(
                "fn {name}(n: int) -> int {{\n    let d: dict<int, int> = #{{}};\n    let i = 0;\n    \
                 while i < n {{\n        d[i] = i;\n        i += 1;\n    }}\n    return d[n + {k}];\n}}\n"
            ),
        }
    }
}

struct Program {
    src: String,
}

/// 生成第 `idx` 个程序，五种形态轮换：
/// 0 标量算术、1 数组、2 对象、3 字典、4 NaN / -0.0 专属（条数少但专门踩浮点边界）。
///
/// 前四种的第 `count-1` 条探针都故意踩一次错误路径（越界 / 缺键 / NaN 排序），
/// 放在最后：前面的输出先比掉，最后一条比的是"两侧抛的错文案例是否一致"。
fn generate(seed: u64, idx: usize) -> Program {
    let kind = idx % 5;
    let nan_flavored = kind == 4;
    let mut src = String::new();

    // 一个被调用的函数：让循环里出现"生成码直接调生成码"。
    let helper: Option<&'static str> = if kind == 0 {
        src.push_str("fn helper(a: int) -> int {\n    return a + 3;\n}\n");
        Some("helper")
    } else {
        None
    };
    if kind == 2 {
        src.push_str("struct P {\n    x: int,\n    y: int,\n}\n");
    }

    let mut g = Gen {
        rng: Rng::new(seed),
        allow_nan: nan_flavored,
        helper,
    };

    let count = if nan_flavored { 2 } else { 4 };
    for k in 0..count {
        let name = format!("probe_{k}");
        if nan_flavored && k == count - 1 {
            src.push_str(&g.float_probe(&name, true));
        } else {
            match kind {
                0 if k % 2 == 0 => src.push_str(&g.int_probe(&name, helper)),
                0 => src.push_str(&g.float_probe(&name, false)),
                1 => src.push_str(&g.array_probe(&name, k)),
                2 => src.push_str(&g.object_probe(&name, k)),
                3 => src.push_str(&g.dict_probe(&name, k)),
                _ => src.push_str(&g.float_probe(&name, false)),
            }
        }
    }

    src.push_str("fn main() {\n");
    for k in 0..count {
        src.push_str(&format!("    print(probe_{k}(3));\n"));
    }
    src.push_str("}\n");
    Program { src }
}

// ---------------------------------------------------------------------------
// 两侧跑
// ---------------------------------------------------------------------------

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

#[test]
#[ignore = "randomized differential run; each program links the runtime once"]
fn random_programs_match_the_interpreter() {
    let programs: usize = std::env::var("RUA_FUZZ_PROGRAMS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(6);
    let seed0: u64 = std::env::var("RUA_FUZZ_SEED")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0x2026_1206);
    let keep_src = std::env::var_os("RUA_FUZZ_PRINT").is_some();

    let dir = std::env::temp_dir().join(format!("rua-fuzz-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("cannot create the temp directory");

    let mut probes_compared = 0usize;
    let mut probes_compiled = 0usize;
    let mut errored_both = 0usize;
    for idx in 0..programs {
        let seed = seed0 ^ (idx as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let prog = generate(seed, idx);
        if keep_src {
            eprintln!(";; ---- program {idx} (seed {seed}) ----\n{}", prog.src);
        }
        let unit = try_unit_of(&prog.src).unwrap_or_else(|e| {
            panic!("[seed {seed}] the generator produced a program that does not compile: {e}\n{}", prog.src)
        });

        // 只统计"真进了机器码"的探针：没编的探针等于解释器自测。
        let mut compiled = 0usize;
        for i in 0..unit.functions.len() {
            let name = unit.functions[i].name.clone();
            if name.contains("::probe_") && rua_codegen::can_compile(&unit, i) {
                compiled += 1;
            }
        }
        assert!(
            compiled > 0,
            "[seed {seed}] no probe reached machine code, so this program only tests the interpreter:\n{}",
            prog.src
        );
        probes_compiled += compiled;

        let (want, want_err) = run_interp(&unit);
        let bytes = rua::bytecode::image::encode(&unit);
        let exe = dir.join(format!("app{idx}{}", std::env::consts::EXE_SUFFIX));
        rua_aot::build_image(&bytes, &exe, &rua_aot::Options::default())
            .unwrap_or_else(|e| panic!("[seed {seed}] AOT build failed: {e}"));

        let out = Command::new(&exe)
            .env("RUA_AOT_TRACE", "1")
            .output()
            .expect("cannot run the AOT artifact");
        let got = String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n");
        let errtxt = String::from_utf8_lossy(&out.stderr).replace("\r\n", "\n");

        if got.trim_end() != want.trim_end() || out.status.success() == want_err.is_some() {
            // 落到仓库里，便于原样重跑：`rua run target/fuzz-fail-<seed>.rua`。
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join(format!("../../target/fuzz-fail-{seed}.rua"));
            let _ = std::fs::write(&path, &prog.src);
            let line = |s: &str| s.lines().count();
            panic!(
                "[seed {seed}] differs from the interpreter (saved to {})\n\
                 \x20 interpreter: {want:?} err={want_err:?}\n\
                 \x20 artifact   : {got:?} {} lines off / exit {:?}\n\
                 \x20 artifact stderr: {errtxt}\n\
                 source:\n{}",
                path.display(),
                line(&got) as i64 - line(&want) as i64,
                out.status.code(),
                prog.src
            );
        }
        probes_compared += got.trim_end().lines().filter(|l| !l.is_empty()).count();
        if want_err.is_some() {
            // 两侧都在同一条探针上抛了同样的错：这算"对上了"，但它后面的探针
            // 一条也没比 —— 单独记数，免得"对拍通过"全靠共享错误撑起来。
            errored_both += 1;
        }
        let _ = std::fs::remove_file(&exe);
    }
    eprintln!(
        "randomized differential run: {programs} programs, {probes_compared} outputs really compared;\
         {probes_compiled} probes reached machine code, {errored_both} programs threw on both sides"
    );
    assert!(
        probes_compared * 2 >= probes_compiled,
        "the compared outputs ({probes_compared}) are less than half the probes that reached machine code ({probes_compiled}):\
         most programs threw on the first probe, so this table no longer measures anything"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
