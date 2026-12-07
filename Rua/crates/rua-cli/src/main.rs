//! `rua` 命令行入口：检查、反汇编、跑脚本。
//!
//! 开发期工具，不追求功能完整。M2：`check`（含模块图）/ `parse` / `run` / `disasm`。
//!
//! 包布局约定（设计文档 §6.0）——**两个目录都是可选的，有就用，没有就当空**：
//!
//! ```text
//! main.rua        入口
//! game.rua        模块本体
//! game/            子模块目录
//! ruai/            接口声明：`ruai/*.ruai` 全部自动加载，不必一个个 `--stub`
//! ruac/            编译缓存：`--cache` 时启用（落盘格式待 M3）
//! ```
//!
//! `.ruai` 收进目录是为了它一多也不散：一个宿主绑定一个文件，文件名只给人看，
//! 解析上全部并入同一张 prelude 表（它们本来就不带模块名）。

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use rua::{ExternalSymbols, Severity};

/// 编译产物的扩展名。带它进来就**不编译**，直接按镜像读（设计文档 §14.8）。
const IMAGE_EXT: &str = "ruab";

/// 接口声明目录。
const RUAI_DIR: &str = "ruai";
/// 编译缓存目录。`--cache` 时确认它存在（v1 只在内存，落盘待 M3）。
const RUAC_DIR: &str = "ruac";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--version") | Some("-V") => {
            println!("rua {}", rua::VERSION);
            ExitCode::SUCCESS
        }
        Some("check") => check(&args[1..]),
        Some("parse") => parse(args.get(1).map(String::as_str)),
        Some("run") => run(&args[1..]),
        Some("export") => export(&args[1..]),
        Some("disasm") => disasm(&args[1..]),
        Some("bench") => bench(&args[1..]),
        // 帮助：`--help` / `-h` / 干脆不给子命令，三种都打同一份。
        Some("--help") | Some("-h") | None => {
            println!("rua {} — 前端 + 模块图 + 字节码", rua::VERSION);
            println!("用法:");
            println!("  rua check <file.rua> [--stub <file.ruai>] [--cache]");
            println!(
                "  rua run <file.rua|file.ruab> [--stub <file.ruai>] [--cache] [--no-check] [--time] [--profile] [-- <脚本参数>…]"
            );
            println!("  rua export <file.rua> [-o out.ruab] [--cache]");
            println!("  rua disasm <file.rua|file.ruab> [--stub <file.ruai>]");
            println!("  rua bench <file.rua> [--n <次数>] [--iters <轮数>] [--no-check]");
            println!("  rua parse <file.rua>");
            println!();
            println!("`ruai/` 下的 `.ruai` 自动加载；`ruac/` 是缓存目录（`--cache`）");
            println!(
                "`--no-check` 让静态错误不阻断执行（推导照跑，代码不变）；`--time` 打阶段耗时"
            );
            println!("`.ruab` 是编译产物镜像：跑它不需要源码，也不需要编译器");
            println!(
                "`run` 里脚本路径之后的位置参数归脚本（`std.env.args()`）；要以 `-` 开头的参数给脚本，写在 `--` 之后"
            );
            println!(
                "退出码：`fn main() -> int` 的返回值，或 `std.process.exit(n)`；运行时错误给 1"
            );
            ExitCode::SUCCESS
        }
        Some(cmd) => {
            eprintln!(
                "rua: 未知子命令 `{cmd}`（可用：check / parse / run / export / disasm / bench，`--help` 看用法）"
            );
            ExitCode::from(2)
        }
    }
}

// ---------------------------------------------------------------- 参数与包根

/// 三个子命令共用的参数。`--stub` 可重复，追加在自动发现的 `ruai/` 之后。
struct Invocation {
    path: String,
    stubs: Vec<String>,
    cache: bool,
    /// `--no-check`：静态错误不阻断执行（推导照跑，代码生成不变）。
    no_check: bool,
    /// `--time`：把解析 / 图 / 编译 / 执行各阶段耗时打到 stderr。
    time: bool,
    /// `--profile`：执行完打印类型反馈旁表（需要 `--features jit-hooks`）。
    profile: bool,
    /// `--jit`：打开 baseline JIT（需要 `--features jit` 构建）。
    jit: bool,
    /// `--out`：`export` 的落盘路径。缺省是输入同名的 `.ruab`。
    out: Option<String>,
    /// `run` 里脚本路径之后的参数，原样交给脚本（`std.env.args()`，ADR-083）。
    ///
    /// 只有 `run` 收：`check` / `disasm` / `export` 是"处理一个文件"的命令，
    /// 多给参数是打错字，报错比默默忽略好。`--` 之后的一律算脚本参数，
    /// 这样脚本自己想读 `--jit` 这类名字也不会被 CLI 抢走。
    script_args: Vec<String>,
}

fn parse_args(cmd: &str, args: &[String]) -> Option<Invocation> {
    let mut path: Option<String> = None;
    let mut stubs = Vec::new();
    let mut cache = false;
    let mut no_check = false;
    let mut time = false;
    let mut profile = false;
    let mut jit = false;
    let mut out: Option<String> = None;
    let mut script_args: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            // `--` 之后全部是脚本参数：脚本可能正好有个参数叫 `--jit`
            "--" => {
                script_args.extend(args[i + 1..].iter().cloned());
                break;
            }
            "--stub" => {
                i += 1;
                match args.get(i) {
                    Some(s) => stubs.push(s.clone()),
                    None => {
                        eprintln!("rua {cmd}: --stub 后面要跟 .ruai 路径");
                        return None;
                    }
                }
            }
            "--cache" => cache = true,
            "--no-check" => no_check = true,
            "--time" => time = true,
            "--profile" => profile = true,
            "--jit" => jit = true,
            "-o" | "--out" => {
                i += 1;
                match args.get(i) {
                    Some(s) => out = Some(s.clone()),
                    None => {
                        eprintln!("rua {cmd}: --out 后面要跟落盘路径");
                        return None;
                    }
                }
            }
            other if path.is_none() => path = Some(other.to_string()),
            // `run` 的多余位置参数是**给脚本的**，不是打错字
            other if cmd == "run" => script_args.push(other.to_string()),
            other => {
                eprintln!("rua {cmd}: 多余的参数 `{other}`");
                return None;
            }
        }
        i += 1;
    }

    let Some(path) = path else {
        eprintln!("rua {cmd}: 缺少文件路径");
        return None;
    };
    if !Path::new(&path).exists() {
        eprintln!("rua: 找不到文件 `{path}`");
        return None;
    }
    Some(Invocation {
        path,
        stubs,
        cache,
        no_check,
        time,
        profile,
        jit,
        out,
        script_args,
    })
}

/// 这个路径是不是编译产物镜像。
fn is_image(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case(IMAGE_EXT))
        .unwrap_or(false)
}

/// 入口文件所在目录就是**包根**，也是模块根。
fn package_root(path: &str) -> (PathBuf, String) {
    let root = Path::new(path)
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    let entry = Path::new(path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("main")
        .to_string();
    (root, entry)
}

// ---------------------------------------------------------------- .ruai 加载

/// 收集包的接口声明：`ruai/*.ruai` 全部加载，再追加显式 `--stub`。
///
/// 返回 `(外部表, 错误数)`。`.ruai` 自身语法错误**算失败**：它是接口真相，
/// 错了就是错了，不能"忽略继续"——那会让检查结论建立在一张缺了东西的表上。
fn load_external(root: &Path, extra: &[String]) -> (ExternalSymbols, usize) {
    let mut external = ExternalSymbols::default();
    let mut errors = 0usize;

    let mut files: Vec<PathBuf> = std::fs::read_dir(root.join(RUAI_DIR))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("ruai"))
        .collect();
    // 排序：诊断顺序稳定，重复声明时"取第一个"也可预期
    files.sort();
    files.extend(extra.iter().map(PathBuf::from));

    for file in files {
        let shown = file.display().to_string();
        let Some(text) = read(&shown) else {
            errors += 1;
            continue;
        };
        let (ext, bag) = ExternalSymbols::from_stub_source(&text);
        for d in &bag {
            if d.severity == Severity::Error {
                errors += 1;
            }
            eprintln!("{}", rua::syntax::render(d, &text, &shown));
        }
        merge_stub(&mut external, ext, &shown);
    }

    (external, errors)
}

/// 把一份 `.ruai` 表并进总表。
///
/// 名字冲突只警告不报错：两个文件声明同一个 trait，多半是复制粘贴留下的，
/// 修法明确（删一个），而它的副作用只是"方法集合取先到的那份"。
fn merge_stub(into: &mut ExternalSymbols, from: ExternalSymbols, from_path: &str) {
    into.assume_complete |= from.assume_complete;
    into.prelude.extend(from.prelude);

    for (name, info) in from.traits {
        if into.traits.contains_key(&name) {
            eprintln!(
                "warning: trait `{name}` 在多个 `.ruai` 里重复声明（{from_path}），取先声明的那份"
            );
        } else {
            into.traits.insert(name, info);
        }
    }
    for (name, span) in from.structs {
        into.structs.entry(name).or_insert(span);
    }
    for (name, sig) in from.fns {
        into.fns.entry(name).or_insert(sig);
    }
}

// ---------------------------------------------------------------- check

/// 语法 + 语义检查（含模块图）**加**一次代码生成。
///
/// 为什么要多跑一遍编译：`as` 的目标未定义、嵌套匿名函数这类错误只在 emit
/// 阶段才看得见。只做语义检查会让它们拖到 `run` 才暴露，用户以为 `check` 通过
/// 就没问题了。
fn check(args: &[String]) -> ExitCode {
    let Some(inv) = parse_args("check", args) else {
        return ExitCode::from(2);
    };
    // `check` 就是来查错的，关掉检查再声称"通过"是自欺
    if inv.no_check {
        eprintln!("rua check: `--no-check` 在这里没有意义（要跑程序请用 `rua run --no-check`）");
        return ExitCode::from(2);
    }
    let (root, entry) = package_root(&inv.path);

    let (mut external, stub_errors) = load_external(&root, &inv.stubs);
    if stub_errors > 0 {
        eprintln!("\n检查失败：{stub_errors} 个 `.ruai` 错误");
        return ExitCode::FAILURE;
    }
    // 标准库的宿主函数签名必须在分析之前进表：`use std::math` 之后
    // `math::sqrt(x)` 的类型检查靠它们（ADR-037）。
    rua::std::declare(&mut external);

    let loader = rua::StdLoader::new(Box::new(rua::core::FsLoader::new(root)));
    let graph = rua::load_module_graph_with(&entry, &loader, &external);
    let Some((warnings, modules, cycles)) = report(&graph, &entry, &inv.path) else {
        return ExitCode::FAILURE;
    };

    if build(&inv).is_none() {
        return ExitCode::FAILURE;
    }

    if cycles > 0 {
        println!(
            "检查通过：{modules} 个模块，{warnings} warning(s)，{cycles} 个声明环（已按 SCC 检查）"
        );
    } else {
        println!("检查通过：{modules} 个模块，{warnings} warning(s)");
    }
    ExitCode::SUCCESS
}

/// 把模块图的诊断打出来。有 error 时打印汇总并返回 `None`；
/// 通过则返回 `(warnings, modules, cycles)`，由调用方决定什么时候说"通过"
/// —— 因为 `check` 还要再跑一次编译，那时候才敢说。
fn report(graph: &rua::ModuleGraph, entry: &str, path: &str) -> Option<(usize, usize, usize)> {
    let mut errors = 0usize;
    let mut warnings = 0usize;

    for &idx in &graph.order {
        let m = &graph.modules[idx];
        let label = if m.logical == entry {
            path.to_string()
        } else {
            m.display_path()
        };
        for d in &m.diagnostics {
            match d.severity {
                Severity::Error => errors += 1,
                Severity::Warning => warnings += 1,
                Severity::Note => {}
            }
            eprintln!("{}", rua::syntax::render(d, &m.src, &label));
        }
    }

    let modules = graph.modules.len();
    let cycles = graph.cycles.len();
    if errors > 0 {
        eprintln!("\n检查失败：{errors} error(s), {warnings} warning(s)，{modules} 个模块");
        None
    } else {
        Some((warnings, modules, cycles))
    }
}

// ---------------------------------------------------------------- run / disasm

/// 编译入口模块所在的**整个模块图**。返回 `Unit` 或 `None`（诊断已打印）。
///
/// `check` 和 `run` 走**同一张**外部表、同一张模块图：否则会出现"check 通过、
/// run 报未知函数"这种两边语义不一致的裂缝。
fn build(inv: &Invocation) -> Option<std::sync::Arc<rua::Unit>> {
    // `.ruab` 走另一条路：不解析、不分析、不 emit。这条分支存在的意义就是
    // "跑产物不需要编译器"——`run` / `disasm` 因此都自动认得镜像。
    if is_image(&inv.path) {
        return load_image(&inv.path, inv.time);
    }

    let (root, entry) = package_root(&inv.path);

    let t0 = std::time::Instant::now();
    let (mut external, stub_errors) = load_external(&root, &inv.stubs);
    if stub_errors > 0 {
        eprintln!("编译失败：{stub_errors} 个 `.ruai` 错误");
        return None;
    }
    rua::std::declare(&mut external);
    let t_stub = t0.elapsed();

    let t1 = std::time::Instant::now();
    let graph = rua::load_module_graph_opts(
        &entry,
        &rua::StdLoader::new(Box::new(rua::core::FsLoader::new(root.clone()))),
        &external,
        rua::LoadOptions {
            check: !inv.no_check,
        },
    );
    let t_graph = t1.elapsed();

    let mut errors = 0usize;
    for &idx in &graph.order {
        let m = &graph.modules[idx];
        let label = if m.logical == entry {
            inv.path.clone()
        } else {
            m.display_path()
        };
        for d in &m.diagnostics {
            if d.severity == Severity::Error {
                errors += 1;
            }
            eprintln!("{}", rua::syntax::render(d, &m.src, &label));
        }
    }
    if errors > 0 {
        eprintln!("编译失败：{errors} error(s)");
        return None;
    }

    let t2 = std::time::Instant::now();
    let mut compiler = rua::Compiler::new(Box::new(rua::StdLoader::new(Box::new(
        rua::core::FsLoader::new(root.clone()),
    ))));
    // 标准库的宿主函数：编译期只需要"名字 + 参数个数"来发 `call_host`。
    for h in rua::std::hosts() {
        compiler = compiler.with_host(h.name, h.params.len());
    }
    if inv.cache {
        // `ruac/` 是这个包的缓存位置：定死它，缓存就永远是"这一份"，不会散
        let dir = root.join(RUAC_DIR);
        if let Err(e) = std::fs::create_dir_all(&dir) {
            eprintln!("warning: 建不了缓存目录 `{}`：{e}", dir.display());
        }
        compiler = compiler.with_cache(rua::CompileCache::new());
    }

    let out = compiler.compile_graph(&graph);
    let t_emit = t2.elapsed();

    if inv.time {
        let ms = |d: std::time::Duration| d.as_secs_f64() * 1000.0;
        eprintln!(
            "time: stub {:.2}ms  graph+analyze {:.2}ms  emit {:.2}ms  modules {}  check {}",
            ms(t_stub),
            ms(t_graph),
            ms(t_emit),
            graph.modules.len(),
            if inv.no_check { "off" } else { "on" },
        );
    }

    match out {
        Ok(unit) => Some(unit),
        Err(e) => {
            eprintln!("编译失败：{}", e.message);
            None
        }
    }
}

/// 读一份 `.ruab`。坏镜像的话把原因原样打出来 —— 校验和 / 版本 / 未知指令
/// 都是"文件不对"，不该伪装成编译错误。
fn load_image(path: &str, time: bool) -> Option<std::sync::Arc<rua::Unit>> {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("rua: 读不了镜像 `{path}`：{e}");
            return None;
        }
    };
    let t0 = std::time::Instant::now();
    match rua::bytecode::image::decode(&bytes) {
        Ok(unit) => {
            if time {
                eprintln!(
                    "time: image {:.2}ms  {} 字节  {} 个函数",
                    t0.elapsed().as_secs_f64() * 1000.0,
                    bytes.len(),
                    unit.functions.len()
                );
            }
            Some(std::sync::Arc::new(unit))
        }
        Err(e) => {
            eprintln!("rua: 镜像 `{path}` 不可用：{e}");
            None
        }
    }
}

/// 打类型反馈旁表（`--profile`）。
///
/// 只读 `Vm` 上一次执行留下的观察，不做任何推断：数字就是解释器实际见过的
/// 次数，JIT 拿它做特化的第一手依据（ADR-004 §10.1 / ADR-005 §6）。
#[cfg(feature = "jit-hooks")]
fn print_profile(unit: &rua::Unit, vm: &rua::Vm) {
    let mut rows: Vec<(u32, String, String)> = Vec::new();
    for (fi, f) in unit.functions.iter().enumerate() {
        let Some(slots) = vm.profiles().get(fi) else {
            continue;
        };
        for (ip, slot) in slots.iter().enumerate() {
            if slot.is_empty() {
                continue;
            }
            let at = match f.locate(ip as u32) {
                Some((line, col)) => format!("{}:{line}:{col}", f.name),
                None => format!("{}:+{ip}", f.name),
            };
            let op = f.code.get(ip).map(|i| i.op.mnemonic()).unwrap_or("?");
            // 算术/比较槽存的是 kind 组合，其余槽存的是 id —— 不能只看
            // `dominant_pair`：id 的低 16 位会被误读成一对 kind。
            let is_pair = matches!(
                op,
                "Add" | "Sub" | "Mul" | "Div" | "Rem" | "Eq" | "Ne" | "Lt" | "Le" | "Gt" | "Ge"
            );
            let saw = if is_pair {
                match (slot.dominant_pair(), slot.second_pair()) {
                    (Some((a, b)), Some((c2, d))) if slot.counts[1] > 0 => {
                        format!("{a:?}+{b:?} / {c2:?}+{d:?}（双态）")
                    }
                    (Some((a, b)), _) => format!("{a:?}+{b:?}"),
                    _ => "?".to_string(),
                }
            } else {
                match slot.dominant() {
                    Some(id) => match op {
                        "GetFieldDyn" | "SetFieldDyn" => format!("字段槽 #{id}"),
                        "CallDyn" => format!("函数 #{id}"),
                        // 高位是内建/宿主标记（`BUILTIN_BIT` / `HOST_BIT`）
                        _ if id & 0x8000_0000 != 0 => "内建 / 宿主".to_string(),
                        _ => format!("目标 #{id}"),
                    },
                    None => format!("多态（另一目标 {} 次）", slot.counts[2]),
                }
            };
            let total = slot.counts[0] + slot.counts[1];
            rows.push((total, at.clone(), format!("{op:<12} {saw}")));
        }
    }
    if rows.is_empty() {
        println!("类型反馈：这次执行没有产生可记录的指令");
        return;
    }
    rows.sort_by(|a, b| b.0.cmp(&a.0));
    println!();
    println!("类型反馈（旁表，共 {} 个点，按命中次数）", rows.len());
    println!("{:>10}  {:<30}  {}", "次数", "位置", "指令 / 观察");
    for (n, at, what) in rows.iter().take(20) {
        println!("{n:>10}  {at:<30}  {what}");
    }
    if rows.len() > 20 {
        println!("… 其余 {} 个点略", rows.len() - 20);
    }
}

#[cfg(not(feature = "jit-hooks"))]
fn print_op_stats(_vm: &rua::Vm) {}

/// 操作码直方图：**动态**执行次数，按占比排序。
///
/// 这张表是"JIT 第一版该覆盖哪几条指令"的唯一依据：静态条数会说
/// `Result::fmt` 很长、`Add` 很短，但跑起来的分布正好相反。
#[cfg(feature = "jit-hooks")]
fn print_op_stats(vm: &rua::Vm) {
    let counts = vm.op_stats();
    let total: u64 = counts.iter().sum();
    if total == 0 {
        return;
    }
    let mut rows: Vec<(u64, &'static str)> = Vec::new();
    for (byte, &n) in counts.iter().enumerate() {
        if n == 0 {
            continue;
        }
        let name = rua::bytecode::op::from_u8(byte as u8)
            .map(|op| op.mnemonic())
            .unwrap_or("?");
        rows.push((n, name));
    }
    rows.sort_by(|a, b| b.0.cmp(&a.0));

    println!();
    println!(
        "操作码直方图（动态执行 {} 条，{} 种操作码）",
        total,
        rows.len()
    );
    println!("{:>12}  {:>7}  {}", "次数", "占比", "指令");
    for (n, name) in rows.iter().take(15) {
        println!(
            "{n:>12}  {:>6.2}%  {name}",
            *n as f64 * 100.0 / total as f64
        );
    }
    if rows.len() > 15 {
        let rest: u64 = rows[15..].iter().map(|(n, _)| *n).sum();
        println!(
            "{:>12}  {:>6.2}%  … 其余 {} 种",
            rest,
            rest as f64 * 100.0 / total as f64,
            rows.len() - 15
        );
    }
}

#[cfg(not(feature = "jit-hooks"))]
fn print_profile(_unit: &rua::Unit, _vm: &rua::Vm) {
    eprintln!("--profile 需要带类型反馈的构建：cargo build -p rua-cli --features jit-hooks");
}

/// JIT 干了什么：编了几个、拒了几个。
///
/// 只报数字不报名字 —— 名字一张表要跟着 `Unit` 走，而真正想知道的是
/// "这次热路径有没有落到机器码上"，一个比例就够。
#[cfg(feature = "jit")]
fn print_jit_stats(vm: &rua::Vm) {
    match vm.jit_stats() {
        Some((compiled, refused)) => {
            eprintln!("jit: 编了 {compiled} 个函数，{refused} 个不含支持的指令（走解释器）");
        }
        None => eprintln!("jit: 没开"),
    }
}

fn run(args: &[String]) -> ExitCode {
    let Some(inv) = parse_args("run", args) else {
        return ExitCode::from(2);
    };
    let Some(unit) = build(&inv) else {
        return ExitCode::FAILURE;
    };

    let mut vm = rua::Vm::new();
    // 标准库的实现挂在编译产物之后：`Unit` 里只有宿主函数的名字，
    // 同一个 `Unit` 换个 `Vm` 也能跑（ADR-037）。
    rua::std::install(&mut vm);
    // 交底产物：`std.thread` 的 `spawn` 要一份 worker 自己能持有的 `Arc<Unit>`，
    // 借来的 `&Unit` 在 `run` 返回时就没了（ADR-066）。
    vm.attach_unit(unit.clone());
    #[cfg(feature = "jit-hooks")]
    if inv.profile {
        vm.set_op_stats(true);
    }
    #[cfg(feature = "jit")]
    if inv.jit {
        vm.set_jit(true);
    }
    #[cfg(not(feature = "jit"))]
    if inv.jit {
        eprintln!("--jit 需要带 JIT 的构建：cargo build -p rua-cli --features jit");
    }
    // 函数名带模块前缀：`main.rua` 的入口是 `main::main`。
    // 镜像也走这一条：`Unit::name` 就是编译时的入口模块名，产物不额外记。
    let entry_fn = format!("{}::main", unit.name);
    // 脚本参数要在这里交底（ADR-083）：VM 不自己读 `std::env::args` ——
    // 它看到的是 `rua run a.rua x y` 全部，分不出哪段是自己的。
    vm.set_args(inv.script_args.clone());
    // 脚本自己的位置也交底：`std.env.script_path()` 靠它，"按脚本目录找资源"
    // 才写得出来（ADR-083）。给绝对路径 —— 相对路径在脚本 `chdir` 之后就错了，
    // 而"资源跟着脚本走"恰恰是换个工作目录调它时才需要的。
    let script_abs = std::path::absolute(&inv.path)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| inv.path.clone());
    vm.set_script_path(script_abs);
    let out = vm.call(&unit, &entry_fn);
    // `process.exit(n)` 会把 `call` 折成 `Ok`，所以这里先看退出码。
    if let Some(code) = vm.exit_code() {
        return ExitCode::from(code.clamp(0, 255) as u8);
    }
    match out {
        Ok(v) => {
            if inv.profile {
                print_op_stats(&vm);
                print_profile(&unit, &vm);
            }
            #[cfg(feature = "jit")]
            if inv.jit {
                print_jit_stats(&vm);
            }
            // `fn main() -> int` 的返回值就是退出码（ADR-083）：这是 shell
            // 里唯一能表达"成功/失败"的通道，不给它等于把脚本锁在演示里。
            ExitCode::from(exit_code_of(&v))
        }
        Err(e) => {
            eprintln!("运行时错误：{e}");
            ExitCode::FAILURE
        }
    }
}

/// `main` 的返回值 → 进程退出码。
///
/// 只认 `int`（`None` 当 0，其余类型当 0 并留一句提示）：`fn main() -> int`
/// 是文档里唯一推荐的签名，别的写法不该悄悄改变退出状态。
fn exit_code_of(v: &rua::Value) -> u8 {
    match v {
        rua::Value::None => 0,
        rua::Value::Int(i) => (*i).clamp(0, 255) as u8,
        other => {
            eprintln!(
                "rua: `main` 返回了 {:?}，只有 `int` 会当退出码（当 0 处理）",
                other.kind()
            );
            0
        }
    }
}

/// `export`：把编译产物写成 `.ruab`。
///
/// 只做一件事——`build()` 拿到 `Unit`，`image::encode` 落盘。**不生成机器码**：
/// 这一档兑现的是"跑产物不需要源码"，不是 AOT（见 `Rua-JIT-与-AOT-基座评估.md` S1）。
fn export(args: &[String]) -> ExitCode {
    let Some(inv) = parse_args("export", args) else {
        return ExitCode::from(2);
    };
    if is_image(&inv.path) {
        eprintln!("rua export: 输入已经是 `.ruab`，没有可导出的东西");
        return ExitCode::from(2);
    }
    let Some(unit) = build(&inv) else {
        return ExitCode::FAILURE;
    };

    let t0 = std::time::Instant::now();
    let bytes = rua::bytecode::image::encode(&unit);
    let ms = t0.elapsed().as_secs_f64() * 1000.0;

    let out = inv.out.clone().unwrap_or_else(|| {
        Path::new(&inv.path)
            .with_extension(IMAGE_EXT)
            .to_string_lossy()
            .into_owned()
    });
    if let Err(e) = std::fs::write(&out, &bytes) {
        eprintln!("rua export: 写不了 `{out}`：{e}");
        return ExitCode::FAILURE;
    }
    println!(
        "导出 {out}：{} 字节，{} 个函数，{} 个符号，{} 个类型（编码 {ms:.2}ms）",
        bytes.len(),
        unit.functions.len(),
        unit.symbols.len(),
        unit.types.len()
    );
    ExitCode::SUCCESS
}

fn disasm(args: &[String]) -> ExitCode {
    let Some(inv) = parse_args("disasm", args) else {
        return ExitCode::from(2);
    };
    let Some(unit) = build(&inv) else {
        return ExitCode::FAILURE;
    };
    for f in &unit.functions {
        print!("{}", rua::disasm::disassemble(f));
    }
    ExitCode::SUCCESS
}

// ---------------------------------------------------------------- 基准

/// 一次基准的原始样本。
struct Sample {
    ns: u128,
    steps: u64,
}

/// `rua bench <file.rua> [--n N] [--iters K]`。
///
/// 约定：脚本的 `main` 接受**一个** `int`（内层次数），返回一个值。
/// 计时只包住 `vm.run`，编译、`Vm::new` 都在计时之外。
fn bench(args: &[String]) -> ExitCode {
    let mut path: Option<String> = None;
    let mut stubs = Vec::new();
    let mut cache = false;
    let mut no_check = false;
    let mut time = false;
    let mut n: i64 = 1_000_000;
    let mut iters: u32 = 5;
    let mut profile = false;
    let mut jit = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--n" => {
                i += 1;
                match args.get(i).and_then(|s| s.parse::<i64>().ok()) {
                    Some(v) => n = v,
                    None => {
                        eprintln!("rua bench: --n 后面要跟整数");
                        return ExitCode::from(2);
                    }
                }
            }
            "--iters" => {
                i += 1;
                match args.get(i).and_then(|s| s.parse::<u32>().ok()) {
                    Some(v) if v > 0 => iters = v,
                    _ => {
                        eprintln!("rua bench: --iters 后面要跟正整数");
                        return ExitCode::from(2);
                    }
                }
            }
            "--stub" => {
                i += 1;
                match args.get(i) {
                    Some(s) => stubs.push(s.clone()),
                    None => {
                        eprintln!("rua bench: --stub 后面要跟 .ruai 路径");
                        return ExitCode::from(2);
                    }
                }
            }
            "--cache" => cache = true,
            "--no-check" => no_check = true,
            "--time" => time = true,
            "--profile" => profile = true,
            "--jit" => jit = true,
            other if path.is_none() => path = Some(other.to_string()),
            other => {
                eprintln!("rua bench: 多余的参数 `{other}`");
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

    let Some(path) = path else {
        eprintln!("rua bench: 缺少文件路径");
        return ExitCode::from(2);
    };
    if !Path::new(&path).exists() {
        eprintln!("rua: 找不到文件 `{path}`");
        return ExitCode::from(2);
    }

    let inv = Invocation {
        path: path.clone(),
        stubs,
        cache,
        no_check,
        time,
        profile,
        jit,
        out: None,
        script_args: Vec::new(),
    };
    let Some(unit) = build(&inv) else {
        return ExitCode::FAILURE;
    };

    let entry = format!("{}::main", unit.name);
    let Some(idx) = rua::Vm::find(&unit, &entry) else {
        eprintln!("rua bench: `{path}` 里没有 `fn main`");
        return ExitCode::FAILURE;
    };
    let want = unit.functions[idx].params;
    if want != 1 {
        eprintln!(
            "rua bench: `{entry}` 需要 1 个 int 参数（内层次数），实际声明了 {want} 个\n\
             \x20 约定写法：`fn main(n: int) -> int {{ ... }}`"
        );
        return ExitCode::from(2);
    }

    // 一轮预热：让 arena / interner 受热，避免第一轮把分配开销算进去
    if let Err(e) = rua::Vm::new().run(&unit, idx, vec![rua::Value::Int(n)]) {
        eprintln!("运行时错误：{e}");
        return ExitCode::FAILURE;
    }

    if cfg!(debug_assertions) {
        eprintln!(
            "警告：这是 debug 构建，数字没有参考价值。用 `cargo run --release -p rua-cli -- bench ...`"
        );
    }

    let mut samples = Vec::with_capacity(iters as usize);
    let mut last: Option<rua::Vm> = None;
    for _ in 0..iters {
        let mut vm = rua::Vm::new();
        // 基准里也装标准库：脚本可能用 `std.math`，而且 `Vm::new` 在计时外，
        // 不影响读数。
        rua::std::install(&mut vm);
        vm.attach_unit(unit.clone());
        #[cfg(feature = "jit-hooks")]
        if profile {
            vm.set_op_stats(true);
        }
        #[cfg(feature = "jit")]
        if jit {
            vm.set_jit(true);
        }
        let t0 = std::time::Instant::now();
        let out = vm.run(&unit, idx, vec![rua::Value::Int(n)]);
        let ns = t0.elapsed().as_nanos();
        match out {
            Ok(_) => {
                samples.push(Sample {
                    ns,
                    steps: vm.steps(),
                });
                // 直方图只留最后一轮：每轮都是同一条路径，留一份够了。
                last = Some(vm);
            }
            Err(e) => {
                eprintln!("运行时错误：{e}");
                return ExitCode::FAILURE;
            }
        }
    }
    if profile {
        if let Some(vm) = &last {
            print_op_stats(vm);
        }
    }

    let mut order: Vec<usize> = (0..samples.len()).collect();
    order.sort_by_key(|&i| samples[i].ns);
    let best = &samples[order[0]];
    let median = &samples[order[order.len() / 2]];

    println!("{path}  n={n}  iters={iters}");
    println!(
        "{:>4}  {:>12}  {:>14}  {:>12}  {:>10}",
        "轮", "耗时", "指令/秒", "ns/指令", "ns/次"
    );
    for (i, s) in samples.iter().enumerate() {
        let (ips, nsi, nsc) = rates(s, n);
        println!(
            "{:>4}  {:>12}  {:>14}  {:>12}  {:>10}",
            i + 1,
            ms(s.ns),
            ips,
            nsi,
            nsc
        );
    }
    println!();
    for (label, s) in [("best", best), ("median", median)] {
        let (ips, nsi, nsc) = rates(s, n);
        println!(
            "{label:<7}{:>12}  {:>14}  {:>12}  {:>10}",
            ms(s.ns),
            ips,
            nsi,
            nsc
        );
    }

    ExitCode::SUCCESS
}

fn ms(ns: u128) -> String {
    format!("{:>8.2} ms", ns as f64 / 1_000_000.0)
}

/// 返回 (百万指令/秒, ns/指令, ns/次)。
fn rates(s: &Sample, n: i64) -> (String, String, String) {
    let secs = s.ns as f64 / 1e9;
    let mips = if secs > 0.0 {
        s.steps as f64 / secs / 1e6
    } else {
        0.0
    };
    let nsi = if s.steps > 0 {
        s.ns as f64 / s.steps as f64
    } else {
        0.0
    };
    let nsc = if n > 0 { s.ns as f64 / n as f64 } else { 0.0 };
    (
        format!("{mips:>10.1} M/s"),
        format!("{nsi:>8.1}"),
        format!("{nsc:>6.1}"),
    )
}

/// 把 AST 的形状打出来。调语法时用，不是给最终用户的功能。
fn parse(path: Option<&str>) -> ExitCode {
    let Some(path) = path else {
        eprintln!("rua parse: 缺少文件路径");
        return ExitCode::from(2);
    };
    let Some(src) = read(path) else {
        return ExitCode::from(2);
    };

    let (module, bag) = rua::parse_source(&src);
    for d in bag.items() {
        if d.severity == Severity::Error {
            eprintln!("{}", rua::syntax::render(d, &src, path));
        }
    }
    println!("{module:#?}");
    if bag.has_errors() {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

fn read(path: &str) -> Option<String> {
    if !Path::new(path).exists() {
        eprintln!("rua: 找不到文件 `{path}`");
        return None;
    }
    match std::fs::read_to_string(path) {
        Ok(s) => Some(s),
        Err(e) => {
            eprintln!("rua: 读不了 `{path}`：{e}");
            None
        }
    }
}


