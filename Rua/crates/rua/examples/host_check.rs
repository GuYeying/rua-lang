//! 最小宿主：注册自己的 trait 与函数，再跑一遍静态检查。
//!
//! `rua check` 只装标准库。宿主的接口活在宿主进程里，所以检查也得在宿主进程里做 ——
//! 这就是接口文件删掉之后的替代形态：**编辑器调这个可执行文件，不是调 `rua`**。
//!
//! ```text
//! cargo run -p rua --example host_check -- examples/host/main.rua
//! ```

use std::path::{Path, PathBuf};

use rua::core::FsLoader;
use rua::{ExternalSymbols, Severity, StdLoader};

fn main() {
    let Some(path) = std::env::args().nth(1) else {
        eprintln!("usage: host_check <file.rua>");
        std::process::exit(2);
    };

    let mut external = ExternalSymbols::default();
    // 标准库那一份：不装的话 `std.*` 全是未知名字
    rua::std::declare(&mut external);
    // 宿主自己的接口 —— 以前写在 `ruai/*.ruai` 里，现在是几行代码
    external.declare_host_fn_full("host_log", &["string"], None);
    external.declare_trait("Clock", &[("now", &[], Some("int"))]);
    // 声明完了、宿主知道自己接口的全貌：查不到就是真不存在，别降级成 warning
    external.assume_complete = true;

    let file = Path::new(&path);
    let root = file
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    // 入口写**模块名**（不带 `.rua`）：loader 自己拼扩展名
    let entry = file
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.clone());
    let loader = StdLoader::new(Box::new(FsLoader::new(root)));
    let graph = rua::load_module_graph_with(&entry, &loader, &external);

    let mut errors = 0usize;
    for &idx in &graph.order {
        let m = &graph.modules[idx];
        let label = if m.logical == entry {
            path.clone()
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
        eprintln!("\ncheck failed: {errors} error(s)");
        std::process::exit(1);
    }
    println!("check passed: {} module(s)", graph.modules.len());
}
