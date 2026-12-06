//! `rua-aot` 的命令行。真正的活在 `rua_aot::` 里 —— 这一层只管参数与打印。

use std::path::PathBuf;
use std::process::ExitCode;

use rua_aot::{Options, Report};

const USAGE: &str = r#"rua-aot —— Rua 的 AOT 编译器（ADR-047）

用法：
  rua-aot build <file.ruab> [-o <out>] [--debug] [--keep] [--emit-obj <file.o>]
  rua-aot stats <file.ruab>

build   把镜像编成本机机器码，链接出一个独立可执行文件。
        没进机器码的函数仍由链进去的解释器跑 —— 它是"加速"不是"全编"。
stats   只报告"哪些函数会被编、哪些不会、为什么"，不产出文件。

选项：
  -o, --out <path>     输出路径（默认与输入同名，扩展名 .exe / 无）
  --emit-obj <path>    额外保留中间产物 .o
  --debug             壳用 debug 构建（快、慢，调试用）
  --keep              保留临时工程目录（排查链接问题用）

环境变量：
  RUA_AOT_RUA_DIR      运行时源码目录（默认 = 编译 rua-aot 时的 crates/rua）
  RUA_AOT_TRACE        产物运行时打印"装了几个 native 函数"到 stderr
"#;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None | Some("-h") | Some("--help") | Some("help") => {
            print!("{USAGE}");
            ExitCode::SUCCESS
        }
        Some("build") => build(&args[1..]),
        Some("stats") => stats(&args[1..]),
        Some(other) => {
            eprintln!("rua-aot: 不认识的子命令 `{other}`\n");
            print!("{USAGE}");
            ExitCode::from(2)
        }
    }
}

fn build(args: &[String]) -> ExitCode {
    let mut input: Option<PathBuf> = None;
    let mut out: Option<PathBuf> = None;
    let mut opts = Options::default();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-o" | "--out" => {
                i += 1;
                out = args.get(i).map(PathBuf::from);
            }
            "--emit-obj" => {
                i += 1;
                opts.emit_obj = args.get(i).map(PathBuf::from);
            }
            "--debug" => opts.debug = true,
            "--keep" => opts.keep = true,
            s if s.starts_with('-') => {
                eprintln!("rua-aot build: 不认识的选项 `{s}`");
                return ExitCode::from(2);
            }
            s => input = Some(PathBuf::from(s)),
        }
        i += 1;
    }

    let Some(input) = input else {
        eprintln!("rua-aot build: 缺输入文件（`rua-aot build <file.ruab>`）");
        return ExitCode::from(2);
    };
    let image = match std::fs::read(&input) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("rua-aot: 读不了 `{}`：{e}", input.display());
            return ExitCode::FAILURE;
        }
    };
    let out = out.unwrap_or_else(|| input.with_extension(if cfg!(windows) { "exe" } else { "" }));

    eprintln!("rua-aot: 链接中（首次要编一遍运行时，之后走增量）…");
    match rua_aot::build_image(&image, &out, &opts) {
        Ok(r) => {
            print_report(&r);
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("rua-aot: {e}");
            ExitCode::FAILURE
        }
    }
}

fn print_report(r: &Report) {
    println!(
        "rua-aot: 函数 {} 个，编成机器码 {} 个（{}%）；代码生成 {:.0} ms，链接 {:.1} s",
        r.total,
        r.n,
        r.percent(),
        r.codegen.as_secs_f64() * 1000.0,
        r.link.as_secs_f64()
    );
    for (name, why) in &r.skipped {
        println!("  未编  {name:<28} {why}");
    }
    let exe_len = std::fs::metadata(&r.exe).map(|m| m.len()).unwrap_or(0);
    println!(
        "  object {} KB   exe {} KB   → {}",
        r.object_len / 1024,
        exe_len / 1024,
        r.exe.display()
    );
    if r.n == 0 {
        println!("  提示：这个镜像里没有一个函数够条件编 —— 产物等于\"带解释器的 runner\"。");
    }
}

fn stats(args: &[String]) -> ExitCode {
    let Some(path) = args.first() else {
        eprintln!("rua-aot stats: 缺输入文件");
        return ExitCode::from(2);
    };
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("rua-aot: 读不了 `{path}`：{e}");
            return ExitCode::FAILURE;
        }
    };
    let unit = match rua_bytecode::image::decode(&bytes) {
        Ok(u) => u,
        Err(e) => {
            eprintln!("rua-aot: 镜像 `{path}` 不可用：{e}");
            return ExitCode::FAILURE;
        }
    };

    let total = unit.functions.len();
    let mut n = 0;
    println!("函数 {total} 个：");
    let dump_meta = std::env::var_os("RUA_AOT_META").is_some();
    for idx in 0..total {
        let f = &unit.functions[idx];
        if rua_codegen::can_compile(&unit, idx) {
            n += 1;
            println!("  编   {}", f.name);
        } else {
            println!(
                "  不编 {:<28} {}",
                f.name,
                rua_aot::why_not(&unit, idx)
            );
        }
        // `RUA_AOT_META=1`：把类型旁表打出来 —— 静态 tier 的一切优化都要先问
        // "这个槽有没有确定类型"，没有这张表就只能靠猜。
        if dump_meta {
            println!(
                "       帧 {} 槽，类型旁表 {} 条",
                f.frame_slots,
                f.type_meta.len()
            );
            for st in &f.type_meta {
                println!(
                    "       r{:<3} type_id=0x{:03X} nullable={} checked_at={}",
                    st.slot, st.type_id, st.nullable, st.checked_at
                );
            }
        }
    }
    println!(
        "合计：{}/{} 个进机器码（{}%）",
        n,
        total,
        if total == 0 { 0 } else { n * 100 / total }
    );
    // 直接调用是构建期的静态判断：这里能看到"有几个调用点真发成了直接 call"。
    // 数字掉下来 = 某个被调方掉出了支持面，那些调用点会静默退回 `h_call`。
    let (direct, fallback) = rua_codegen::count_call_sites(&unit);
    println!("调用点：{direct} 个直接调用 / {fallback} 个退回 h_call");
    ExitCode::SUCCESS
}
