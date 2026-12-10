//! `wasm32-unknown-unknown` 宿主：把一段 `.rua` 源码跑起来。
//!
//! 这个 crate 存在的理由是"能跑"和"好用"之间那层胶水。WASM 侧真正的障碍
//! 从来不是语言内核（那一层零改动就能编、能跑，见
//! `others/Rua-WASM-平台体检.md`），而是三件宿主侧的事：
//!
//! 1. **没有 stdout**：`Vm::set_output` 把 `print` 接进一个缓冲区，
//!    JS 侧用 `rua_out_ptr` / `rua_out_len` 取走。
//! 2. **没有文件系统**：源码从 JS 传进来（`rua_alloc` + 写入 + `rua_run`），
//!    走 `MemoryLoader`，不碰 `FsLoader`。
//! 3. **`std::time` 在 wasm 上会 panic**：所以这个 crate 不带 `std-time`。
//!    要时间就自己 `vm.register("now_ms", …)` 挂一个宿主函数。
//!
//! 导出的五个函数就是全部 ABI（无 `extern "C"` 结构体、无返回值所有权问题）：
//!
//! | 导出 | 作用 |
//! | --- | --- |
//! | `rua_alloc(len) -> ptr` | 要一块 `len` 字节的输入缓冲，返回它在 wasm 线性内存里的地址 |
//! | `rua_run(len) -> i32` | 把缓冲里前 `len` 字节当**源码**跑（单文件），返回退出码 |
//! | `rua_run_image(len) -> i32` | 同上，但内容是 `.ruab` 镜像（多模块、不含前端） |
//! | `rua_out_ptr() -> ptr` | 输出的起始地址 |
//! | `rua_out_len() -> usize` | 输出的字节数 |
//!
//! 退出码：`0` 正常、非 0 = `main` 的返回值、`2` = 编译或运行出错（错误文本
//! 也写进输出缓冲）。
//!
//! **每次 `rua_run` 都会清空输出缓冲**，`rua_out_ptr` 拿到的是内部 `Vec` 的地址，
//! 下一次 `rua_run` 之后失效 —— JS 侧要"取完立刻 decode"，不要跨调用持有。
//!
//! ```js
//! const { instance } = await WebAssembly.instantiate(bytes, {});
//! const { memory, rua_alloc, rua_run, rua_out_ptr, rua_out_len } = instance.exports;
//!
//! const src = new TextEncoder().encode('fn main() { print("hi"); }');
//! const p = rua_alloc(src.length);
//! new Uint8Array(memory.buffer, p, src.length).set(src);
//! const code = rua_run(src.length);
//! const out = new TextDecoder().decode(
//!   new Uint8Array(memory.buffer, rua_out_ptr(), rua_out_len())
//! );
//! ```

use std::cell::RefCell;

use rua::Value;

thread_local! {
    /// 输入缓冲。`rua_alloc` 只负责"要一块足够大的地"，内容由 JS 写进来。
    static IN: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    /// 输出缓冲。`print` 的每一段都追加到这里。
    static OUT: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// `print` 的一段内容 → 输出缓冲。
///
/// **要自己补换行**：`Vm::emit_output` 给的就是"一段"，换行是 `use_stdout`
/// 那条路用 `println!` 加的。不补的话整段输出会粘成一行 —— 这是 8 处现有
/// 调用方一致的做法，不是这里的怪癖。
fn push_out(s: &str) {
    OUT.with(|o| {
        let mut o = o.borrow_mut();
        o.extend_from_slice(s.as_bytes());
        o.push(b'\n');
    });
}

/// 要一块 `len` 字节的输入缓冲，返回地址。
///
/// 每次调用都**清空并重设长度** —— 上一次的源码不留在里面，免得"这次只写了
/// 一半"时把上次的尾巴当成本次的结尾。
///
/// 返回的地址在 `Vec` 扩容后失效，所以调用方拿到之后要立刻写，不要在中间
/// 再调 `rua_alloc`。
#[unsafe(no_mangle)]
pub extern "C" fn rua_alloc(len: usize) -> *mut u8 {
    IN.with(|b| {
        let mut b = b.borrow_mut();
        b.clear();
        b.resize(len, 0);
        b.as_mut_ptr()
    })
}

/// 把输入缓冲里前 `len` 字节当源码跑，返回退出码。
///
/// `0` = `main` 正常返回（或返回 0），非 0 = `main` 的返回值，`2` = 编译或
/// 运行出错。错误文本也写进输出缓冲，JS 侧一次就能拿到。
///
/// **只跑单文件**：`mod util;` 这种要别的模块的写法在这里找不到文件（没有
/// 文件系统）。多模块请走 `rua_run_image`。
///
/// 只在 `source` feature 下导出（默认开）。关掉它，这个符号就不存在 ——
/// 前面没有"判断要不要编"的分支，是链接期直接没有。
#[cfg(feature = "source")]
#[unsafe(no_mangle)]
pub extern "C" fn rua_run(len: usize) -> i32 {
    OUT.with(|o| o.borrow_mut().clear());

    // 输入拷成 `String`：`IN` 的借用不能跨过 `run`（那里要再借 `OUT`）。
    let src = IN.with(|b| {
        let b = b.borrow();
        let end = len.min(b.len());
        String::from_utf8_lossy(&b[..end]).to_string()
    });

    match run(&src) {
        Ok(code) => code,
        Err(msg) => {
            push_out(&format!("error: {msg}"));
            2
        }
    }
}

/// 把输入缓冲里前 `len` 字节当 `.ruab` 镜像跑，返回退出码。
///
/// 这是**生产路径**：`rua export x.rua -o x.ruab` 出来的东西原样喂进来，
/// 省掉整个前端（分析 + 编译），启动快、体积小，而且 `mod` 多模块已经在
/// 镜像里了 —— 源码路径做不到这一点，因为 wasm 里没有文件系统。
#[unsafe(no_mangle)]
pub extern "C" fn rua_run_image(len: usize) -> i32 {
    OUT.with(|o| o.borrow_mut().clear());

    let bytes = IN.with(|b| {
        let b = b.borrow();
        b[..len.min(b.len())].to_vec()
    });

    match run_image(&bytes) {
        Ok(code) => code,
        Err(msg) => {
            push_out(&format!("error: {msg}"));
            2
        }
    }
}

/// 输出的起始地址。取完立刻 decode，下一次 `rua_run` 之后失效。
#[unsafe(no_mangle)]
pub extern "C" fn rua_out_ptr() -> *const u8 {
    OUT.with(|o| o.borrow().as_ptr())
}

/// 输出有多少字节。
#[unsafe(no_mangle)]
pub extern "C" fn rua_out_len() -> usize {
    OUT.with(|o| o.borrow().len())
}

fn fresh_vm() -> rua::Vm {
    let mut vm = rua::Vm::new();
    rua::std::install(&mut vm);
    vm.set_output(push_out);
    vm
}

fn run_image(bytes: &[u8]) -> Result<i32, String> {
    let unit = rua::bytecode::image::decode(bytes).map_err(|e| e.to_string())?;
    // 入口名是 `<crate>::main`，crate 名取自**源文件名**（`rua export demo.rua`
    // 得到 `demo::main`），所以只能读 `unit.name`，不能写死 `main::main`。
    let entry = format!("{}::main", unit.name);
    let mut vm = fresh_vm();
    let v = vm.call(&unit, &entry).map_err(|e| e.message)?;
    Ok(exit_code(v))
}

fn exit_code(v: Value) -> i32 {
    match v {
        Value::Int(i) => i as i32,
        _ => 0,
    }
}

#[cfg(feature = "source")]
fn run(src: &str) -> Result<i32, String> {
    use rua::core::MemoryLoader;

    // 一次 `rua_run` 就是一次完整的"源码 → 分析 → 编译 → 执行"。WASM 里没有
    // 文件系统，所有模块都在内存里；`std` 的 `.rua` 源码由 `StdLoader` 编进
    // 二进制（`include_str!`），所以 `use std::math` 照常工作。
    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
    let loader = rua::StdLoader::new(Box::new(inner));

    let mut ext = rua::ExternalSymbols::default();
    rua::std::declare(&mut ext);
    let graph = rua::load_module_graph_with("main", &loader, &ext);

    let errs: Vec<String> = graph
        .modules
        .iter()
        .flat_map(|m| {
            m.diagnostics
                .iter()
                .filter(|d| d.severity == rua::Severity::Error)
                .map(|d| d.message.clone())
        })
        .collect();
    if !errs.is_empty() {
        return Err(errs.join("\n"));
    }

    let mut cc = rua::Compiler::new(Box::new(loader));
    for h in rua::std::hosts() {
        cc = cc.with_host(h.name, h.params.len());
    }
    let unit = cc.compile_graph(&graph).map_err(|e| e.message)?;

    let mut vm = fresh_vm();
    let v = vm.call(&unit, "main::main").map_err(|e| e.message)?;
    Ok(exit_code(v))
}
