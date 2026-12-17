//! `rua` 命令行入口：检查、反汇编、跑脚本。
//!
//! 开发期工具，不追求功能完整。M2：`check`（含模块图）/ `parse` / `run` / `disasm`。
//!
//! 包布局约定（设计文档 §6.0）——**这两个目录都是可选的，有就用，没有就当空**：
//!
//! ```text
//! main.rua        入口
//! game.rua        模块本体
//! game/            子模块目录
//! ruac/            编译缓存：`--cache` 时启用（落盘格式待 M3）
//! ```
//!
//! **没有接口文件这一层**（原来的 `.ruai` / `ruai/` 已删）。宿主函数的签名
//! 由宿主自己 `declare` 进 `ExternalSymbols`：标准库走 `rua::std::declare`，
//! 第三方宿主走自己的 `#[rua::module]` 生成的 `declare(ext)`。
//! 编辑器要检查，调 `rua check`（或宿主自己的 `check` 子命令）——它内部
//! 已经把该有的声明都装进去了，不需要一份跨进程的接口文件。

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use rua::{ExternalSymbols, Severity};

/// 编译产物的扩展名。带它进来就**不编译**，直接按镜像读（设计文档 §14.8）。
const IMAGE_EXT: &str = "ruab";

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
        Some("bindings") => bindings(),
        Some("parse") => parse(args.get(1).map(String::as_str)),
        Some("run") => run(&args[1..]),
        Some("export") => export(&args[1..]),
        Some("disasm") => disasm(&args[1..]),
        Some("bench") => bench(&args[1..]),
        // 帮助：`--help` / `-h` / 干脆不给子命令，三种都打同一份。
        Some("--help") | Some("-h") | None => {
            println!("rua {} — front end + module graph + bytecode", rua::VERSION);
            println!("usage:");
            println!("  rua check <file.rua> [--cache] [--message-format=json]");
            println!("  rua bindings");
            println!(
                "  rua run <file.rua|file.ruab> [--cache] [--no-check] [--time] [--profile] [-- <script args>...]"
            );
            println!("  rua export <file.rua> [-o out.ruab] [--cache]");
            println!("  rua disasm <file.rua|file.ruab>");
            println!("  rua bench <file.rua> [--n <count>] [--iters <rounds>] [--no-check]");
            println!("  rua parse <file.rua>");
            println!();
            println!("`ruac/` is the cache directory (`--cache`)");
            println!(
                "`--no-check` keeps static errors from blocking execution (inference still runs, code is unchanged); `--time` prints per-stage timings"
            );
            println!(
                "`check --message-format=json` prints machine-readable diagnostics on stdout (protocol v1; logs stay on stderr)"
            );
            println!("`.ruab` is a compiled artifact image: running it needs neither sources nor a compiler");
            println!(
                "in `run`, positional arguments after the script path go to the script (`std.env.args()`); to pass an argument that starts with `-`, put it after `--`"
            );
            println!(
                "exit code: the value returned by `fn main() -> int`, or `std.process.exit(n)`; runtime errors give 1"
            );
            ExitCode::SUCCESS
        }
        Some(cmd) => {
            eprintln!(
                "rua: unknown subcommand `{cmd}` (available: check / parse / run / export / disasm / bench; see `--help`)"
            );
            ExitCode::from(2)
        }
    }
}

// ---------------------------------------------------------------- 参数与包根

/// 诊断输出格式。默认是给人看的文本；`json` 给编辑器插件 / 宿主工具消费。
#[derive(Clone, Copy, PartialEq, Eq)]
enum MessageFormat {
    Text,
    Json,
}

/// 三个子命令共用的参数。
struct Invocation {
    path: String,
    cache: bool,
    /// `--no-check`：静态错误不阻断执行（推导照跑，代码生成不变）。
    no_check: bool,
    /// 诊断输出格式（`check --message-format=json`）。
    message_format: MessageFormat,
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
    let mut cache = false;
    let mut no_check = false;
    let mut message_format = MessageFormat::Text;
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
            "--cache" => cache = true,
            "--no-check" => no_check = true,
            "--message-format" => {
                i += 1;
                let Some(value) = args.get(i) else {
                    eprintln!("rua {cmd}: --message-format needs a value (json)");
                    return None;
                };
                match parse_message_format(value) {
                    Some(f) => message_format = f,
                    None => {
                        eprintln!("rua {cmd}: unknown message format `{value}` (supported: json)");
                        return None;
                    }
                }
            }
            other if other.starts_with("--message-format=") => {
                let value = &other["--message-format=".len()..];
                match parse_message_format(value) {
                    Some(f) => message_format = f,
                    None => {
                        eprintln!("rua {cmd}: unknown message format `{value}` (supported: json)");
                        return None;
                    }
                }
            }
            "--time" => time = true,
            "--profile" => profile = true,
            "--jit" => jit = true,
            "-o" | "--out" => {
                i += 1;
                match args.get(i) {
                    Some(s) => out = Some(s.clone()),
                    None => {
                        eprintln!("rua {cmd}: --out needs a destination path");
                        return None;
                    }
                }
            }
            other if path.is_none() => path = Some(other.to_string()),
            // `run` 的多余位置参数是**给脚本的**，不是打错字
            other if cmd == "run" => script_args.push(other.to_string()),
            other => {
                eprintln!("rua {cmd}: unexpected argument `{other}`");
                return None;
            }
        }
        i += 1;
    }

    let Some(path) = path else {
        eprintln!("rua {cmd}: missing a file path");
        return None;
    };
    if !Path::new(&path).exists() {
        eprintln!("rua: cannot find file `{path}`");
        return None;
    }
    if message_format == MessageFormat::Json && cmd != "check" {
        eprintln!("rua {cmd}: --message-format=json is only supported by `check`");
        return None;
    }
    Some(Invocation {
        path,
        cache,
        no_check,
        message_format,
        time,
        profile,
        jit,
        out,
        script_args,
    })
}

fn parse_message_format(value: &str) -> Option<MessageFormat> {
    match value {
        "json" => Some(MessageFormat::Json),
        "text" => Some(MessageFormat::Text),
        _ => None,
    }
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

// ---------------------------------------------------------------- check

/// 打印标准库对外导出的接口清单（`render_rua` 的 CLI 出口）。
///
/// 只覆盖 `rua::std`：CLI 进程里没有第三方宿主的 `declare`，你自己的
/// `#[rua::ty]` / `#[rua::func]` 要由宿主自己渲染（`ext.render_rua()`）。
/// 这份输出是给人看的，不参与编译，也不要回灌给编译器。
fn bindings() -> ExitCode {
    let mut ext = ExternalSymbols::default();
    rua::std::declare(&mut ext);
    print!("{}", ext.render_rua());
    ExitCode::SUCCESS
}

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
        eprintln!("rua check: `--no-check` means nothing here (use `rua run --no-check` to run a program)");
        return ExitCode::from(2);
    }
    if inv.message_format == MessageFormat::Json {
        return check_json(&inv);
    }
    let (root, entry) = package_root(&inv.path);

    let mut external = ExternalSymbols::default();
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
            "check passed: {modules} modules, {warnings} warning(s), {cycles} declaration cycle(s) (checked as SCCs)"
        );
    } else {
        println!("check passed: {modules} modules, {warnings} warning(s)");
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
        eprintln!("\ncheck failed: {errors} error(s), {warnings} warning(s), {modules} modules");
        None
    } else {
        Some((warnings, modules, cycles))
    }
}

// ---------------------------------------------------------------- check: JSON 协议

/// `rua check --message-format=json`（协议 v1）。
///
/// 约定：**stdout 只写一个 JSON 文档，诊断全部进 `diagnostics`，日志只走 stderr**。
/// 这样编辑器插件和嵌入 Rua 的宿主检查器可以共用同一套消费端，不需要解析人类可读文本。
/// 退出码：0 = 通过，1 = 有 error 诊断，2 = 参数 / 调用失败。
fn check_json(inv: &Invocation) -> ExitCode {
    let (root, entry) = package_root(&inv.path);

    let mut external = ExternalSymbols::default();
    rua::std::declare(&mut external);
    let loader = rua::StdLoader::new(Box::new(rua::core::FsLoader::new(root)));
    let graph = rua::load_module_graph_with(&entry, &loader, &external);

    let mut items: Vec<JsonDiagnostic> = Vec::new();
    let mut errors = 0usize;
    let mut warnings = 0usize;
    for &idx in &graph.order {
        let m = &graph.modules[idx];
        let label = if m.logical == entry {
            inv.path.clone()
        } else {
            m.display_path()
        };
        for d in &m.diagnostics {
            match d.severity {
                Severity::Error => errors += 1,
                Severity::Warning => warnings += 1,
                Severity::Note => {}
            }
            items.push(JsonDiagnostic::from_graph(d, &label, &m.src, "check"));
        }
    }

    let modules = graph.modules.len();
    let cycles = graph.cycles.len();
    if errors > 0 {
        print_json(&items, false, errors, warnings, modules, cycles);
        return ExitCode::FAILURE;
    }

    match compile_checked_graph(inv, &graph) {
        Ok(()) => {
            print_json(&items, true, 0, warnings, modules, cycles);
            ExitCode::SUCCESS
        }
        Err(message) => {
            items.push(JsonDiagnostic::compile_error(&inv.path, &message));
            print_json(&items, false, errors + 1, warnings, modules, cycles);
            ExitCode::FAILURE
        }
    }
}

/// 在已经加载好的模块图上跑一次 emit，确认 `as` 目标、匿名函数嵌套这类只在
/// 代码生成阶段暴露的错误也能被 `check` 抓到（不再重复加载模块图 / 重复打印诊断）。
fn compile_checked_graph(
    inv: &Invocation,
    graph: &rua::ModuleGraph,
) -> Result<(), String> {
    let (root, _) = package_root(&inv.path);
    let mut compiler = rua::Compiler::new(Box::new(rua::StdLoader::new(Box::new(
        rua::core::FsLoader::new(root.clone()),
    ))));
    for h in rua::std::hosts() {
        compiler = compiler.with_host(h.name, h.params.len());
    }
    if inv.cache {
        let dir = root.join(RUAC_DIR);
        if let Err(e) = std::fs::create_dir_all(&dir) {
            eprintln!(
                "warning: cannot create the cache directory `{}`: {e}",
                dir.display()
            );
        }
        compiler = compiler.with_cache(rua::CompileCache::new());
    }

    let t0 = std::time::Instant::now();
    let out = compiler.compile_graph(graph);
    if inv.time {
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        eprintln!("time: emit {ms:.2}ms  modules {}", graph.modules.len());
    }
    out.map(|_| ()).map_err(|e| e.message)
}

struct JsonDiagnostic {
    path: String,
    line: u32,
    col: u32,
    end_line: u32,
    end_col: u32,
    severity: &'static str,
    message: String,
    notes: Vec<String>,
    phase: &'static str,
}

impl JsonDiagnostic {
    fn from_graph(d: &rua::Diagnostic, path: &str, src: &str, phase: &'static str) -> Self {
        let line = if d.span.line == 0 { 1 } else { d.span.line };
        let col = if d.span.col == 0 { 1 } else { d.span.col };
        let (end_line, end_col) = end_position(src, &d.span, line, col);
        Self {
            path: absolute_display(path),
            line,
            col,
            end_line,
            end_col,
            severity: d.severity.as_str(),
            message: d.message.clone(),
            notes: d.notes.clone(),
            phase,
        }
    }

    fn compile_error(path: &str, message: &str) -> Self {
        Self {
            path: absolute_display(path),
            line: 1,
            col: 1,
            end_line: 1,
            end_col: 2,
            severity: "error",
            message: message.to_string(),
            notes: Vec::new(),
            phase: "compile",
        }
    }
}

fn absolute_display(path: &str) -> String {
    std::path::absolute(Path::new(path))
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| path.to_string())
}

/// 1 起的 `line` / `col` → 1 起的结束行列（end 排他）。
/// `span.start/end` 是 UTF-8 字节偏移；列按字符数计算，避免把中文算成三列。
fn end_position(src: &str, span: &rua::Span, line: u32, col: u32) -> (u32, u32) {
    if span.end <= span.start {
        return (line, col.saturating_add(1));
    }
    let Some(slice) = src.get(span.start as usize..span.end as usize) else {
        return (line, col.saturating_add(1));
    };
    let mut parts = slice.split('\n');
    let first = parts.next().unwrap_or("");
    let mut extra_lines = 0u32;
    let mut last_chars = first.chars().count() as u32;
    for part in parts {
        extra_lines += 1;
        last_chars = part.chars().count() as u32;
    }
    if extra_lines == 0 {
        (line, col.saturating_add(last_chars.max(1)))
    } else {
        (line.saturating_add(extra_lines), last_chars + 1)
    }
}

fn print_json(
    items: &[JsonDiagnostic],
    ok: bool,
    errors: usize,
    warnings: usize,
    modules: usize,
    cycles: usize,
) {
    let mut out = String::from("{\"protocolVersion\":1,\"tool\":\"rua\",\"version\":\"");
    out.push_str(&json_escape(rua::VERSION));
    out.push_str("\",\"ok\":");
    out.push_str(if ok { "true" } else { "false" });
    out.push_str(&format!(
        ",\"errors\":{errors},\"warnings\":{warnings},\"modules\":{modules},\"cycles\":{cycles},\"diagnostics\":["
    ));
    for (i, d) in items.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str("{\"path\":\"");
        out.push_str(&json_escape(&d.path));
        out.push_str(&format!(
            "\",\"line\":{},\"col\":{},\"endLine\":{},\"endCol\":{},\"severity\":\"{}\",\"message\":\"",
            d.line, d.col, d.end_line, d.end_col, d.severity
        ));
        out.push_str(&json_escape(&d.message));
        out.push_str("\",\"notes\":[");
        for (j, note) in d.notes.iter().enumerate() {
            if j > 0 {
                out.push(',');
            }
            out.push('"');
            out.push_str(&json_escape(note));
            out.push('"');
        }
        out.push_str("],\"phase\":\"");
        out.push_str(d.phase);
        out.push_str("\"}");
    }
    out.push_str("]}");
    println!("{out}");
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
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
    let mut external = ExternalSymbols::default();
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
        eprintln!("compilation failed: {errors} error(s)");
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
            eprintln!("warning: cannot create the cache directory `{}`: {e}", dir.display());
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
            eprintln!("compilation failed: {}", e.message);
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
            eprintln!("rua: cannot read the image `{path}`: {e}");
            return None;
        }
    };
    let t0 = std::time::Instant::now();
    match rua::bytecode::image::decode(&bytes) {
        Ok(unit) => {
            if time {
                eprintln!(
                    "time: image {:.2}ms  {} bytes  {} functions",
                    t0.elapsed().as_secs_f64() * 1000.0,
                    bytes.len(),
                    unit.functions.len()
                );
            }
            Some(std::sync::Arc::new(unit))
        }
        Err(e) => {
            eprintln!("rua: the image `{path}` is unusable: {e}");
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
                        format!("{a:?}+{b:?} / {c2:?}+{d:?} (two states)")
                    }
                    (Some((a, b)), _) => format!("{a:?}+{b:?}"),
                    _ => "?".to_string(),
                }
            } else {
                match slot.dominant() {
                    Some(id) => match op {
                        "GetFieldDyn" | "SetFieldDyn" => format!("field slot #{id}"),
                        "CallDyn" => format!("function #{id}"),
                        // 高位是内建/宿主标记（`BUILTIN_BIT` / `HOST_BIT`）
                        _ if id & 0x8000_0000 != 0 => "builtin / host".to_string(),
                        _ => format!("target #{id}"),
                    },
                    None => format!("polymorphic (another target {} times)", slot.counts[2]),
                }
            };
            let total = slot.counts[0] + slot.counts[1];
            rows.push((total, at.clone(), format!("{op:<12} {saw}")));
        }
    }
    if rows.is_empty() {
        println!("type feedback: this run produced no recordable instruction");
        return;
    }
    rows.sort_by(|a, b| b.0.cmp(&a.0));
    println!();
    println!("type feedback (side table, {} sites, by hit count)", rows.len());
    println!("{:>10}  {:<30}  {}", "hits", "site", "instruction / observation");
    for (n, at, what) in rows.iter().take(20) {
        println!("{n:>10}  {at:<30}  {what}");
    }
    if rows.len() > 20 {
        println!("… {} more sites elided", rows.len() - 20);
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
        "opcode histogram ({} dynamic instructions, {} opcodes)",
        total,
        rows.len()
    );
    println!("{:>12}  {:>7}  {}", "hits", "share", "instruction");
    for (n, name) in rows.iter().take(15) {
        println!(
            "{n:>12}  {:>6.2}%  {name}",
            *n as f64 * 100.0 / total as f64
        );
    }
    if rows.len() > 15 {
        let rest: u64 = rows[15..].iter().map(|(n, _)| *n).sum();
        println!(
            "{:>12}  {:>6.2}%  … {} more opcodes",
            rest,
            rest as f64 * 100.0 / total as f64,
            rows.len() - 15
        );
    }
}

#[cfg(not(feature = "jit-hooks"))]
fn print_profile(_unit: &rua::Unit, _vm: &rua::Vm) {
    eprintln!("--profile needs a build with type feedback: cargo build -p rua-cli --features jit-hooks");
}

/// JIT 干了什么：编了几个、拒了几个。
///
/// 只报数字不报名字 —— 名字一张表要跟着 `Unit` 走，而真正想知道的是
/// "这次热路径有没有落到机器码上"，一个比例就够。
#[cfg(feature = "jit")]
fn print_jit_stats(vm: &rua::Vm) {
    match vm.jit_stats() {
        Some((compiled, refused)) => {
            eprintln!("jit: compiled {compiled} functions, {refused} contain unsupported instructions (interpreted)");
        }
        None => eprintln!("jit: off"),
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
        eprintln!("--jit needs a build with JIT: cargo build -p rua-cli --features jit");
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
            eprintln!("runtime error: {e}");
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
                "rua: `main` returned {:?}; only `int` becomes the exit code (treated as 0)",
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
        eprintln!("rua export: the input is already a `.ruab`, nothing to export");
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
        eprintln!("rua export: cannot write `{out}`: {e}");
        return ExitCode::FAILURE;
    }
    println!(
        "exported {out}: {} bytes, {} functions, {} symbols, {} types (encoded in {ms:.2}ms)",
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
    // 融合报告（ADR-088）。**判据来自 `rua::fuse`**，和 VM 里跑的是同一份代码；
    // 这里只负责把结论印出来，不重新判断一遍。
    //
    // 只对闭包（`__lambda_N`）报：别的函数不会作为 `map` 的闭包被融合，
    // 给每个函数都打一行会把反汇编淹掉。
    let (mut fused, mut updates, mut skipped) = (0usize, 0usize, 0usize);
    for f in &unit.functions {
        print!("{}", rua::disasm::disassemble(f));
        if !f.name.contains("__lambda_") {
            continue;
        }
        let note = match rua::fuse::analyze(f) {
            Ok(plan) => {
                fused += 1;
                // "形状命中"不是"一定会融"：实参那批元素还得都是**同一种**句柄。
                // 这里只说形状 —— 静态层没有元素的运行期类型，说满了就是撒谎。
                format!("可融合 {}（整批同一种类型时才走批量）", plan.describe(&unit))
            }
            // 写字段的闭包不归 `map` 那一套管，是 `column.update` 的就地更新计划。
            // 单独报一行，别混进"闭包融合"的命中数里 —— 它只服务列，不是所有内建。
            Err(why) => match rua::fuse::analyze_update(f) {
                Ok(plan) => {
                    updates += 1;
                    format!(
                        "可融合（仅 column.update 就地更新）：{}（认不出的形状逐行回退）",
                        plan.describe(&unit)
                    )
                }
                Err(_) => {
                    skipped += 1;
                    format!("不融合：{why}")
                }
            },
        };
        println!("; {}: {note}", f.name);
    }
    if fused + updates + skipped > 0 {
        println!("; ---- 闭包融合：{fused} 个形状命中，{skipped} 个回退（逐元素调用）");
        if updates > 0 {
            println!("; ---- 列就地更新：{updates} 个形状命中（仅 column.update 用）");
        }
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
                        eprintln!("rua bench: --n needs an integer");
                        return ExitCode::from(2);
                    }
                }
            }
            "--iters" => {
                i += 1;
                match args.get(i).and_then(|s| s.parse::<u32>().ok()) {
                    Some(v) if v > 0 => iters = v,
                    _ => {
                        eprintln!("rua bench: --iters needs a positive integer");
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
                eprintln!("rua bench: unexpected argument `{other}`");
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

    let Some(path) = path else {
        eprintln!("rua bench: missing a file path");
        return ExitCode::from(2);
    };
    if !Path::new(&path).exists() {
        eprintln!("rua: cannot find file `{path}`");
        return ExitCode::from(2);
    }

    let inv = Invocation {
        path: path.clone(),
        cache,
        no_check,
        message_format: MessageFormat::Text,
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
        eprintln!("rua bench: `{path}` has no `fn main`");
        return ExitCode::FAILURE;
    };
    let want = unit.functions[idx].params;
    if want != 1 {
        eprintln!(
            "rua bench: `{entry}` takes one int argument (the inner iteration count) but declares {want}\n\
             \x20  conventional form: `fn main(n: int) -> int {{ ... }}`"
        );
        return ExitCode::from(2);
    }

    // 一轮预热：让 arena / interner 受热，避免第一轮把分配开销算进去。
    // 预热必须和正式轮**装同一套东西**：只 `Vm::new()` 的话，任何用 `std` 的脚本
    // （`math::sqrt`、`thread::spawn`、`io::read_all`）都会在这里报"宿主函数没注册"
    // —— 而这条错误看起来像脚本写错了，实际上量不了的就是标准库脚本。
    let mut warm = rua::Vm::new();
    rua::std::install(&mut warm);
    warm.attach_unit(unit.clone());
    if let Err(e) = warm.run(&unit, idx, vec![rua::Value::Int(n)]) {
        eprintln!("runtime error: {e}");
        return ExitCode::FAILURE;
    }

    if cfg!(debug_assertions) {
        eprintln!(
            "warning: this is a debug build, so the numbers mean nothing. Use `cargo run --release -p rua-cli -- bench ...`"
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
                eprintln!("runtime error: {e}");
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
        "round", "time", "instr/s", "ns/instr", "ns/iter"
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
        eprintln!("rua parse: missing a file path");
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
        eprintln!("rua: cannot find file `{path}`");
        return None;
    }
    match std::fs::read_to_string(path) {
        Ok(s) => Some(s),
        Err(e) => {
            eprintln!("rua: cannot read `{path}`: {e}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_escape_handles_control_and_quotes() {
        assert_eq!(json_escape("a\"b\\c\nd\te"), "a\\\"b\\\\c\\nd\\te");
        assert_eq!(json_escape("\u{01}\u{08}\u{0c}"), "\\u0001\\b\\f");
        assert_eq!(json_escape("中文 ok"), "中文 ok");
    }

    #[test]
    fn end_position_counts_chars_not_utf8_bytes() {
        let src = "let 名字 = 1;\n";
        let span = rua::Span::new(4, 10, 1, 5);
        assert_eq!(end_position(src, &span, 1, 5), (1, 7));
    }

    #[test]
    fn end_position_handles_multiline_and_empty_spans() {
        let src = "let a = 1;\nlet b = 2;\n";
        let span = rua::Span::new(0, 21, 1, 1);
        assert_eq!(end_position(src, &span, 1, 1), (2, 11));
        let empty = rua::Span::new(5, 5, 1, 6);
        assert_eq!(end_position(src, &empty, 1, 6), (1, 7));
    }

    #[test]
    fn message_format_parser() {
        assert!(parse_message_format("json") == Some(MessageFormat::Json));
        assert!(parse_message_format("text") == Some(MessageFormat::Text));
        assert!(parse_message_format("xml").is_none());
    }
}


