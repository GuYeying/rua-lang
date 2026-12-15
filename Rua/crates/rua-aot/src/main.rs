//! `rua-aot` 的命令行。真正的活在 `rua_aot::` 里 —— 这一层只管参数与打印。

use std::path::PathBuf;
use std::process::ExitCode;

use rua_aot::{Options, Report};

const USAGE: &str = r#"rua-aot — the Rua AOT compiler (ADR-047)

usage:
  rua-aot build <file.ruab> [-o <out>] [--debug] [--keep] [--emit-obj <file.o>]
  rua-aot stats <file.ruab>

build   Compile the image into native machine code and link a standalone executable.
        Functions that did not make it into machine code still run on the linked
        interpreter — this is an accelerator, not a full compiler.
stats   Report which functions would be compiled, which would not, and why,
        without producing any file.

options:
  -o, --out <path>     output path (defaults to the input name, .exe / no extension)
  --emit-obj <path>    also keep the intermediate .o
  --debug              build the wrapper in debug mode (faster build, slower run)
  --keep               keep the temporary project directory (for link debugging)

environment:
  RUA_AOT_RUA_DIR      runtime source directory (defaults to crates/rua at build time)
  RUA_AOT_TRACE        have the artifact print how many native functions it installed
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
            eprintln!("rua-aot: unknown subcommand `{other}`\n");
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
                eprintln!("rua-aot build: unknown option `{s}`");
                return ExitCode::from(2);
            }
            s => input = Some(PathBuf::from(s)),
        }
        i += 1;
    }

    let Some(input) = input else {
        eprintln!("rua-aot build: missing the input file (`rua-aot build <file.ruab>`)");
        return ExitCode::from(2);
    };
    let image = match std::fs::read(&input) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("rua-aot: cannot read `{}`: {e}", input.display());
            return ExitCode::FAILURE;
        }
    };
    let out = out.unwrap_or_else(|| input.with_extension(if cfg!(windows) { "exe" } else { "" }));

    eprintln!("rua-aot: linking (the runtime is built once, then incrementally)...");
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
        "rua-aot: {} functions, {} compiled to machine code ({}%); codegen {:.0} ms, link {:.1} s",
        r.total,
        r.n,
        r.percent(),
        r.codegen.as_secs_f64() * 1000.0,
        r.link.as_secs_f64()
    );
    for (name, why) in &r.skipped {
        println!("  skip  {name:<28} {why}");
    }
    let exe_len = std::fs::metadata(&r.exe).map(|m| m.len()).unwrap_or(0);
    println!(
        "  object {} KB   exe {} KB   → {}",
        r.object_len / 1024,
        exe_len / 1024,
        r.exe.display()
    );
    if r.n == 0 {
        println!("  note: no function in this image qualifies, so the artifact is just a runner with an interpreter.");
    }
}

fn stats(args: &[String]) -> ExitCode {
    let Some(path) = args.first() else {
        eprintln!("rua-aot stats: missing the input file");
        return ExitCode::from(2);
    };
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("rua-aot: cannot read `{path}`: {e}");
            return ExitCode::FAILURE;
        }
    };
    let unit = match rua_bytecode::image::decode(&bytes) {
        Ok(u) => u,
        Err(e) => {
            eprintln!("rua-aot: the image `{path}` is unusable: {e}");
            return ExitCode::FAILURE;
        }
    };

    let total = unit.functions.len();
    let mut n = 0;
    println!("{total} functions:");
    let dump_meta = std::env::var_os("RUA_AOT_META").is_some();
    for idx in 0..total {
        let f = &unit.functions[idx];
        if rua_codegen::can_compile(&unit, idx) {
            n += 1;
            println!("  compiled  {}", f.name);
        } else {
            println!(
                "  skipped {:<28} {}",
                f.name,
                rua_aot::why_not_detailed(&unit, idx)
            );
        }
        // `RUA_AOT_META=1`：把类型旁表打出来 —— 静态 tier 的一切优化都要先问
        // "这个槽有没有确定类型"，没有这张表就只能靠猜。
        if dump_meta {
            println!(
                "       {} frame slots, {} type-feedback entries",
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
        "total: {}/{} compiled to machine code ({}%)",
        n,
        total,
        if total == 0 { 0 } else { n * 100 / total }
    );
    // 直接调用是构建期的静态判断：这里能看到"有几个调用点真发成了直接 call"。
    // 数字掉下来 = 某个被调方掉出了支持面，那些调用点会静默退回 `h_call`。
    let (direct, fallback) = rua_codegen::count_call_sites(&unit);
    println!("call sites: {direct} direct / {fallback} fall back to h_call");
    ExitCode::SUCCESS
}
