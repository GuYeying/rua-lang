//! AOT 编译器（ADR-047）：`.ruab` 进，独立可执行文件出。
//!
//! 三件事，按顺序：
//! 1. **编**：把镜像里"能编"的函数交给 `rua-codegen`，后端换 `ObjectModule`
//!    （JIT 用的是 `JITModule`，那是两者唯一的差别），落一个 `.o`。
//! 2. **表**：`.o` 里带一张 `rua_aot_table`（第 0 项是长度，之后每项一个入口
//!    地址，`0` = 没编），运行期由 `Vm::install_natives` 装进去。
//! 3. **链**：生成一个只有二十来行的宿主壳，把镜像与 `.o` 一起交给 rustc
//!    链接，得到"自带运行时"的 exe。
//!
//! 为什么壳要现编：Rua 的运行时（VM / std / 分配器）是 Rust 代码。把 `.o`
//! 与运行时链在一起是**链接器**的活，而"用哪个运行时、开哪些 feature"是
//! Cargo 的活。所以这一步老实调 `cargo rustc`，产物是一个真的、能拷到别的
//! 机器上跑的 exe —— 代价是 AOT 工具**需要 Rust 工具链**，这一条写在 ADR 的
//! "未覆盖"里。
//!
//! 没进机器码的函数（数组 / 对象 / 闭包 / 字符串拼接…）**照样能跑**：解释器
//! 也在那个 exe 里。AOT 在这一档的定位是"把够条件的函数换成机器码"，不是"全编"。

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use cranelift_codegen::settings::{self, Configurable};
use cranelift_module::{DataDescription, Linkage, Module};
use cranelift_object::{ObjectBuilder, ObjectModule};

use rua_bytecode::unit::Unit;

// ---------------------------------------------------------------------------
// 编：镜像 → .o
// ---------------------------------------------------------------------------

/// 本机的 ISA。
///
/// `is_pic`：**按目标平台分**。
/// - Windows 的 PE 由链接器生成基址重定位，绝对寻址可以直接用 —— 那样
///   helper 调用是 rel32 直调，不绕 GOT。实测（ADR-047 §4）这一层对
///   "每条算术都调一次 helper"的浮点循环是可见的。
/// - Linux / macOS 默认出 PIE，非 PIC 的绝对寻址链不过（`R_X86_64_32S`
///   之类），必须 PIC。
fn isa() -> Result<cranelift_codegen::isa::OwnedTargetIsa, String> {
    let mut flag = settings::builder();
    let pic = if cfg!(windows) { "false" } else { "true" };
    flag.set("is_pic", pic).map_err(|e| e.to_string())?;
    flag.set("opt_level", "speed").map_err(|e| e.to_string())?;
    cranelift_native::builder()
        .map_err(|e| format!("this machine is not a target Cranelift knows: {e}"))?
        .finish(settings::Flags::new(flag))
        .map_err(|e| e.to_string())
}

/// 一次编译的结果。
pub struct Compiled {
    /// 目标文件内容。
    pub object: Vec<u8>,
    /// 编进机器码的函数数。
    pub n: usize,
    /// 函数表长度。
    pub total: usize,
    /// `(函数名, 为什么没编)`。
    pub skipped: Vec<(String, String)>,
}

/// 把整份镜像编成一个 `.o`。
pub fn compile(unit: &Unit) -> Result<Compiled, String> {
    let mut module = ObjectModule::new(
        ObjectBuilder::new(isa()?, "rua_aot", cranelift_module::default_libcall_names())
            .map_err(|e| e.to_string())?,
    );

    let total = unit.functions.len();
    let mut compiled: Vec<(usize, cranelift_module::FuncId)> = Vec::new();
    let mut skipped = Vec::new();

    for idx in 0..total {
        let f = &unit.functions[idx];
        if !rua_codegen::can_compile(unit, idx) {
            let why = why_not_detailed(unit, idx);
            skipped.push((f.name.clone(), why));
            continue;
        }
        let name = format!("rua_aot_fn_{idx}");
        // 直接调用：所有函数编进同一个 `ObjectModule`、符号名按下标固定、谁编了
        // 在这里就已经定下来 —— 这三个条件 JIT 一个都不满足（ADR-063）。
        let fid = rua_codegen::emit(&mut module, unit, idx, Linkage::Export, &name, true)
            .map_err(|e| format!("cannot compile function `{}`: {e}", f.name))?;
        compiled.push((idx, fid));
    }

    // 入口表：`[长度, fn0, fn1, ...]`，按**函数下标**排，没编的填 0。
    //
    // 表本身 `Linkage::Export` 导出，壳里 `extern "C"` 声明同名 static 就能
    // 拿到首地址 —— 机器码与 Rust 之间只需要这一根指针。
    let mut table = vec![0u8; 8 * (1 + total)];
    table[..8].copy_from_slice(&(total as u64).to_le_bytes());
    let mut data = DataDescription::new();
    data.define(table.into_boxed_slice());
    for (idx, fid) in &compiled {
        let fr = module.declare_func_in_data(*fid, &mut data);
        data.write_function_addr((8 * (1 + idx)) as u32, fr);
    }
    let did = module
        .declare_data("rua_aot_table", Linkage::Export, true, false)
        .map_err(|e| e.to_string())?;
    module.define_data(did, &data).map_err(|e| e.to_string())?;

    let product = module.finish();
    let object = product.object.write().map_err(|e| e.to_string())?;
    Ok(Compiled {
        object,
        n: compiled.len(),
        total,
        skipped,
    })
}

/// 这个函数为什么没编 —— 报告里要说人话，不然"编了 7 个"是个无从下手的数字。
///
/// **外加**一行"那它靠什么跑"：闭包体是一串方法调用 / 字段读的那种，编不进 AOT
/// （`CallMethodDyn` 不算内联指令），但会被 `map` / `filter` / `for_each` 的批量内核
/// 接管（ADR-088）。两条结论要一起给，否则读报告的人只看到"跳过"，会以为这里是
/// 性能黑洞。`build` 与 `stats` 都走这一条，报告口径只有一份。
pub fn why_not_detailed(unit: &Unit, idx: usize) -> String {
    let mut why = why_not(unit, idx);
    if let Ok(plan) = rua_bytecode::fuse::analyze(&unit.functions[idx]) {
        // 单独一行、缩进对齐：上面那句是"为什么没编"，这句是"那它靠什么跑"。
        why.push_str(&format!(
            "\n        ↳ 融合可接管（ADR-088）：{}",
            plan.describe(unit)
        ));
    }
    why
}

pub fn why_not(unit: &Unit, idx: usize) -> String {
    let f = &unit.functions[idx];
    if f.code.is_empty() {
        return "empty body".to_string();
    }
    if let Some(bad) = f.code.iter().find(|i| !rua_codegen::supported(i.op)) {
        return format!("contains {:?} (outside the supported set)", bad.op);
    }
    let inline = f
        .code
        .iter()
        .filter(|i| rua_codegen::is_inline(i.op))
        .count();
    format!(
        "the inlined share is {}% ({} / {}), below {}% — compiling would be slower",
        inline * 100 / f.code.len(),
        inline,
        f.code.len(),
        rua_codegen::INLINE_PCT
    )
}

// ---------------------------------------------------------------------------
// 链：.o + 镜像 + 壳 → exe
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct Options {
    /// 壳用 debug 构建。
    pub debug: bool,
    /// 保留临时工程与 `.o`。
    pub keep: bool,
    /// 额外把 `.o` 拷一份到这里。
    pub emit_obj: Option<PathBuf>,
}

pub struct Report {
    pub exe: PathBuf,
    pub n: usize,
    pub total: usize,
    pub skipped: Vec<(String, String)>,
    pub object_len: usize,
    pub codegen: Duration,
    pub link: Duration,
}

impl Report {
    pub fn percent(&self) -> usize {
        if self.total == 0 {
            0
        } else {
            self.n * 100 / self.total
        }
    }
}

/// 全流程：镜像 → `.o` → exe。`out` 是最终产物路径。
///
/// 临时工程在**固定位置**（`.o` 的路径要稳定，`-C link-arg` 才不用每次变），
/// 所以同一进程里两个构建不能并行 —— 并行跑测试就会互相覆盖 `app.o`，
/// 出现"产物是上一条用例的"。这里用一把锁挡住；跨进程（同时开两个终端）
/// 没有锁，写进用法说明里。
pub fn build_image(image: &[u8], out: &Path, opts: &Options) -> Result<Report, String> {
    static WORK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = WORK.lock().unwrap_or_else(|e| e.into_inner());

    let unit = rua_bytecode::image::decode(image).map_err(|e| format!("the image is unusable: {e}"))?;

    let t0 = Instant::now();
    let done = compile(&unit)?;
    let codegen = t0.elapsed();

    // 临时工程：位置固定，`.o` 与镜像的路径才是稳定的，`-C link-arg` 不用每次变。
    let work = std::env::temp_dir().join("rua-aot");
    prepare_work(&work, image, &done.object)?;
    if let Some(p) = &opts.emit_obj {
        std::fs::write(p, &done.object).map_err(|e| format!("cannot write `{}`: {e}", p.display()))?;
    }

    let t1 = Instant::now();
    link(&work, opts.debug)?;
    let link = t1.elapsed();

    let built = work
        .join("target")
        .join(if opts.debug { "debug" } else { "release" })
        .join(format!("rua-aot-app{}", std::env::consts::EXE_SUFFIX));
    if let Some(dir) = out.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    std::fs::copy(&built, out)
        .map_err(|e| format!("cannot copy `{}` → `{}`: {e}", built.display(), out.display()))?;
    if !opts.keep {
        let _ = std::fs::remove_file(work.join("app.o"));
    }

    Ok(Report {
        exe: out.to_path_buf(),
        n: done.n,
        total: done.total,
        skipped: done.skipped,
        object_len: done.object.len(),
        codegen,
        link,
    })
}

/// 写临时工程：镜像、`.o`、壳的源码（`Cargo.toml` 每次重写，路径会变）。
fn prepare_work(work: &Path, image: &[u8], object: &[u8]) -> Result<(), String> {
    std::fs::create_dir_all(work.join("src")).map_err(|e| e.to_string())?;
    std::fs::write(work.join("app.ruab"), image).map_err(|e| e.to_string())?;
    std::fs::write(work.join("app.o"), object).map_err(|e| e.to_string())?;

    let rua_dir = std::env::var("RUA_AOT_RUA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            // 编译 rua-aot 时的源码树：`crates/rua-aot` 的隔壁就是 `crates/rua`。
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .map(|p| p.join("rua"))
                .unwrap_or_else(|| PathBuf::from("crates/rua"))
        });
    if !rua_dir.join("Cargo.toml").exists() {
        return Err(format!(
            "cannot find the runtime source directory `{}`; set RUA_AOT_RUA_DIR to point at crates/rua",
            rua_dir.display()
        ));
    }
    let deps = rua_dir
        .to_string_lossy()
        .replace('\\', "/")
        .replace('"', "");

    // `[workspace]` 是空的：这个临时工程绝不能"被收养"进别的工作区。
    let manifest = format!(
        r#"[package]
name = "rua-aot-app"
version = "0.0.0"
edition = "2024"
publish = false

[workspace]

[dependencies]
# `io` / `host-env` match the CLI (scripts can read files and see their own
# argv); `aot` turns on the table-install + direct-call half of the runtime.
rua = {{ path = "{deps}", features = ["io", "host-env", "aot"] }}
"#
    );
    std::fs::write(work.join("Cargo.toml"), manifest).map_err(|e| e.to_string())?;
    std::fs::write(work.join("src/main.rs"), WRAPPER).map_err(|e| e.to_string())?;
    Ok(())
}

/// 宿主壳。**它不认识任何一个脚本函数** —— 只做四件事：读镜像、装 std、
/// 装入口表、调 `main`。所以它是一段常量，与具体项目无关。
const WRAPPER: &str = r#"// generated by `rua-aot`; do not edit by hand.
//
// 四段：镜像（`include_bytes!`）→ 解释器 + 标准库 → AOT 入口表（`.o` 里的
// `rua_aot_table`，由 `-C link-arg` 链进来）→ 调入口。

use std::sync::Arc;

unsafe extern "C" {
    /// `[长度, fn0, fn1, ...]`，`0` 表示这个函数没编、走解释器。
    static rua_aot_table: [usize; 0];
}

fn main() {
    let image: &[u8] = include_bytes!("../app.ruab");
    let unit = match rua::bytecode::image::decode(image) {
        Ok(u) => Arc::new(u),
        Err(e) => {
            eprintln!("rua-aot: the image is unusable: {e}");
            std::process::exit(2);
        }
    };

    let mut vm = rua::Vm::new();
    rua::std::install(&mut vm);
    // **必须交底**：含 `await` 的入口当协程推（`run_coro` 要一份 `Arc<Unit>`
    // 才能开窗口），`std.thread` 的 worker 也要一份自己持得住的。少了这一句，
    // 异步程序在 AOT 产物里一跑就报"推协程前要先把 unit 装进来"——
    // 而解释器路径（`rua run`）一直是装了的，所以只在 AOT 这边露头。
    vm.attach_unit(Arc::clone(&unit));
    // SAFETY：表是本次链接进来的产物，里头每一项都是同一份镜像编出来的
    // `(vm, base, func) -> u64`。
    unsafe { vm.install_natives(&raw const rua_aot_table as *const usize) };

    // 排障用：机器码到底装上没有。设了这个变量才打印，正常运行一个字都不多。
    if std::env::var_os("RUA_AOT_TRACE").is_some() {
        eprintln!("rua-aot: installed {} native functions", vm.native_count());
    }

    let entry = format!("{}::main", unit.name);
    // 脚本参数：AOT 产物没有 `rua run` 那一层，`argv[0]` 是产物自己，
    // 所以只跳过它（ADR-083）。少了这一句，`std.env.args()` 在 AOT 里
    // 会把产物路径当成第一个业务参数 —— 解释器能跑、编出来跑不对。
    vm.set_args(std::env::args().skip(1).collect());
    // 产物自己的路径就是"脚本的位置"：`env::script_path()` 在 AOT 里指向 exe，
    // 这也正是"资源跟着产物走"该有的答案。取绝对路径，理由同 CLI 那边。
    if let Some(exe) = std::env::args().next() {
        let exe = std::path::absolute(&exe)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or(exe);
        vm.set_script_path(exe);
    }
    // 只量"脚本执行"这一段（不含进程启动与镜像解码），才和 `rua bench` 同一口径。
    let t0 = std::time::Instant::now();
    let out = vm.call(&unit, &entry);
    let dt = t0.elapsed();
    if std::env::var_os("RUA_AOT_TIME").is_some() {
        eprintln!("time: {:.3}ms", dt.as_secs_f64() * 1000.0);
    }
    // `process.exit(n)` 把 `call` 折成 `Ok`，先看它；否则看 `main` 的返回值。
    if let Some(code) = vm.exit_code() {
        std::process::exit(code);
    }
    match out {
        Ok(rua::Value::None) => {}
        Ok(rua::Value::Int(code)) => std::process::exit(code.clamp(0, 255) as i32),
        Ok(_) => {}
        Err(e) => {
            eprintln!("runtime error: {e}");
            std::process::exit(1);
        }
    }
}
"#;

fn link(work: &Path, debug: bool) -> Result<(), String> {
    let obj = work.join("app.o");
    let manifest = work.join("Cargo.toml");
    let target = work.join("target");

    let mut cmd = Command::new("cargo");
    // `cargo rustc`（不是 `build`）：`-C link-arg` 只能落到**最终这个 bin 的
    // 链接调用**上。用 `RUSTFLAGS` 会把它带给所有依赖 —— 连过程宏 dylib 都
    // 要被迫链接一个它不认识的 `.o`，直接 LNK2001。
    cmd.arg("rustc")
        .arg("--manifest-path")
        .arg(&manifest)
        .arg("--target-dir")
        .arg(&target)
        .arg("--bin")
        .arg("rua-aot-app");
    if !debug {
        cmd.arg("--release");
    }
    // 唯一需要交给链接器的东西：那个 `.o`。
    cmd.arg("--").arg("-C").arg(format!(
        "link-arg={}",
        obj.to_string_lossy().replace('\\', "/")
    ));

    let out = cmd.output().map_err(|e| format!("cannot start cargo: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).into_owned());
    }
    Ok(())
}
