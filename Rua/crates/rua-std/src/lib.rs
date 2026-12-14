//! 标准库：`std.*` 的脚本源码与宿主实现（ADR-037）。
//!
//! 三层，边界是"谁的假设"：
//!
//! 1. **语言核心**（`rua-core` / `rua-vm`）：不知道 std 存在。VM 里唯一的
//!    外部假设是 `print` 写哪儿——那个已经改成可替换的 sink（`Vm::set_output`）。
//! 2. **这一层**：`std.result`（纯脚本，只有类型）、`std.path` / `std.math`
//!    （**恒在**，纯计算，不碰操作系统）、`std.string`（纯计算，经宿主函数）、
//!    `std.time`（要操作系统时钟，feature 控制）。全部关掉之后语言照样能跑，
//!    只是没有预先写好的函数可用。
//! 3. **宿主**：文件、控制台、网络。设计文档 §12.8 明确说这些不进标准库
//!    ——"脚本核心不假设有文件系统"。宿主想要就自己注册。
//!
//! 这一层不做成"编译期内建"（`Builtin` 的编号是语言的，加一个就多一条
//! 永久契约），而是走**宿主函数**通道：`rua-std` 声明签名（编译期能查类型）、
//! 注册实现（运行期真正干活）。这样 `no_std` 宿主可以整层不要。

// 三个 feature 全关（`no_std` 最小面）时，实现代码整片消失，只剩空壳：
// 辅助函数没人用、`install` 的 `vm` 没人碰。那些"未使用"警告在这里没有意义。
#![cfg_attr(
    not(any(feature = "string", feature = "std-time", feature = "io")),
    allow(unused_imports, unused_variables, unused_mut, dead_code)
)]

use rua_analysis::ExternalSymbols;
use rua_core::{
    ErrorKind, LoaderError, ModuleLoader, ModuleSource, Revision, RuaError, Span, Value,
};
use rua_vm::{HostFn, Vm};
use std::rc::Rc;
// 异步 io 的 installer 要给每个宿主函数留一份池的 `Arc`（只开 `thread` 时用不到）。
#[cfg(feature = "io")]
use std::sync::Arc;
#[cfg(feature = "io")]
use rua_core::wire::Wire;

// 线程池被两件事共用：`std.thread`（ADR-066）与 `std.io` 的异步版（ADR-068）。
// 所以 io 单独开着也要有这个模块 —— 池本身不依赖脚本层的线程能力。
#[cfg(any(feature = "thread", feature = "io"))]
mod thread;

// ---------------------------------------------------------------- 脚本源码

/// 一个内嵌的 std 模块。
pub struct StdModule {
    /// 逻辑路径，`use` 里写的那个（`std.math`）。
    pub path: &'static str,
    /// 源码。编进 `.rodata`，不读磁盘。
    pub body: &'static str,
}

/// 编进二进制的模块表。按 feature 过滤 —— 没开 `std-time` 时
/// `use std::time` 就是"模块未找到"，不是编译通过、运行期才炸。
pub const SOURCES: &[StdModule] = &[
    StdModule {
        path: "std.result",
        body: include_str!("../../../std/result.rua"),
    },
    // `std.path` 不挂 feature：它只处理字符串，不碰文件系统（ADR-081）
    StdModule {
        path: "std.path",
        body: include_str!("../../../std/path.rua"),
    },
    // `std.env` / `std.process`（ADR-083）：**宿主能力**，不挂默认面。
    // `env::cwd` 是文件系统的坐标、`args` 是宿主进程的命令行、`exit` 改进程
    // 状态 —— 嵌进引擎的脚本不该有。关掉之后 `use std::env` 是"模块未找到"，
    // 不是编译过、运行期才说没注册。
    #[cfg(feature = "host-env")]
    StdModule {
        path: "std.env",
        body: include_str!("../../../std/env.rua"),
    },
    #[cfg(feature = "host-env")]
    StdModule {
        path: "std.process",
        body: include_str!("../../../std/process.rua"),
    },
    // `std.math` **不挂 feature**（ADR-087）：它的九条里七条和 `float` 上的方法
    // 是同一批 f64 运算，关掉也只少 `pow` / `pi` 两样 —— 一个只值两条函数的
    // 配置维度，不值当。开着它反而让"同一段代码换个构建就编译不过"消失。
    StdModule {
        path: "std.math",
        body: include_str!("../../../std/math.rua"),
    },
    #[cfg(feature = "string")]
    StdModule {
        path: "std.string",
        body: include_str!("../../../std/string.rua"),
    },
    #[cfg(feature = "std-time")]
    StdModule {
        path: "std.time",
        body: include_str!("../../../std/time.rua"),
    },
    #[cfg(feature = "io")]
    StdModule {
        path: "std.io",
        body: include_str!("../../../std/io.rua"),
    },
    #[cfg(feature = "thread")]
    StdModule {
        path: "std.thread",
        body: include_str!("../../../std/thread.rua"),
    },
];

/// 标准库加载器：先查内嵌表，查不到再交给下层（通常是文件系统）。
///
/// 优先级写死：**`std.*` 先查内嵌表**。磁盘上放一个 `std/math.rua` 也盖不掉
/// 它——线上行为不会因为运行目录里多了个文件而变。
pub struct StdLoader {
    inner: Box<dyn ModuleLoader>,
}

impl StdLoader {
    pub fn new(inner: Box<dyn ModuleLoader>) -> Self {
        Self { inner }
    }

    /// 这个路径有没有内嵌源码。`graph` 用它区分"有源码的标准库模块"与
    /// "只剩声明的宿主模块"——后者仍然跳过加载。
    pub fn has_source(path: &str) -> bool {
        SOURCES.iter().any(|m| m.path == path)
    }

    /// 这一版编进来了哪些模块。诊断与文档生成用。
    pub fn modules() -> impl Iterator<Item = &'static str> {
        SOURCES.iter().map(|m| m.path)
    }
}

impl ModuleLoader for StdLoader {
    fn load(&self, path: &str) -> Result<ModuleSource, LoaderError> {
        if let Some(m) = SOURCES.iter().find(|m| m.path == path) {
            return Ok(ModuleSource {
                path: m.path.to_string(),
                text: m.body.to_string(),
                revision: Revision::of(m.body),
            });
        }
        self.inner.load(path)
    }

    fn exists(&self, path: &str) -> bool {
        Self::has_source(path) || self.inner.exists(path)
    }
}

// ---------------------------------------------------------------- 宿主函数

/// 一个宿主函数的声明：名字、每个参数的类型、返回类型。
///
/// 类型串按源码的样子写，编进 `ExternalSymbols` 之后调用点会真的检查
/// （ADR-035）——`math::sqrt("x")` 编译期就报错，不用等宿主里 `host_*` 发现。
pub struct HostDecl {
    pub name: &'static str,
    pub params: &'static [&'static str],
    /// `None` = `any`（要 `as` 才能当具体类型用）。
    pub ret: Option<&'static str>,
}

// **不挂 feature**：九条里七条和 `float` 上的方法是同一批 f64 运算，关掉只少
// `pow` / `pi`。为一个只值两条函数的差异留一个配置维度，换来的是"同一段脚本
// 换个构建就编译不过"—— 不划算（ADR-087）。
const MATH_HOSTS: &[HostDecl] = &[
    HostDecl { name: "__std_math_sqrt", params: &["float"], ret: Some("float") },
    HostDecl { name: "__std_math_pow", params: &["float", "float"], ret: Some("float") },
    HostDecl { name: "__std_math_floor", params: &["float"], ret: Some("float") },
    HostDecl { name: "__std_math_ceil", params: &["float"], ret: Some("float") },
    HostDecl { name: "__std_math_round", params: &["float"], ret: Some("float") },
    HostDecl { name: "__std_math_abs", params: &["number"], ret: Some("number") },
    HostDecl { name: "__std_math_min", params: &["number", "number"], ret: Some("number") },
    HostDecl { name: "__std_math_max", params: &["number", "number"], ret: Some("number") },
    HostDecl { name: "__std_math_pi", params: &[], ret: Some("float") },
];

#[cfg(feature = "string")]
const STRING_HOSTS: &[HostDecl] = &[
    HostDecl { name: "__std_string_split", params: &["string", "string"], ret: Some("array<string>") },
    HostDecl { name: "__std_string_join", params: &["array<string>", "string"], ret: Some("string") },
    HostDecl { name: "__std_string_trim", params: &["string"], ret: Some("string") },
    HostDecl { name: "__std_string_starts_with", params: &["string", "string"], ret: Some("bool") },
    HostDecl { name: "__std_string_ends_with", params: &["string", "string"], ret: Some("bool") },
    HostDecl { name: "__std_string_contains", params: &["string", "string"], ret: Some("bool") },
    HostDecl { name: "__std_string_index_of", params: &["string", "string"], ret: Some("int") },
    HostDecl { name: "__std_string_replace", params: &["string", "string", "string"], ret: Some("string") },
    HostDecl { name: "__std_string_repeat", params: &["string", "int"], ret: Some("string") },
    HostDecl { name: "__std_string_to_upper", params: &["string"], ret: Some("string") },
    HostDecl { name: "__std_string_to_lower", params: &["string"], ret: Some("string") },
    HostDecl { name: "__std_string_parse_int", params: &["string"], ret: Some("int?") },
    HostDecl { name: "__std_string_parse_float", params: &["string"], ret: Some("float?") },
    // `s.len()` / `s.substr(1, 3)`：字符串过去只能 `split("")` 再取长度，
    // 既慢又绕。`len` 按**字符**算（不是字节），和 `split("")` 的口径一致。
    HostDecl { name: "__std_string_len", params: &["string"], ret: Some("int") },
    HostDecl { name: "__std_string_substr", params: &["string", "int", "int"], ret: Some("string") },
    // `s.split_lines()`（ADR-044）。`split("\n")` 会把 CRLF 的 `\r` 留在行尾、
    // 还会在末尾多给一个空串 —— 这两件事每个读文件的人都要自己处理一遍。
    HostDecl { name: "__std_string_split_lines", params: &["string"], ret: Some("array<string>") },
    // `count(s, part)`：**不分配**地数出现次数（ADR-086）。
    HostDecl { name: "__std_string_count", params: &["string", "string"], ret: Some("int") },
];

#[cfg(feature = "std-time")]
const TIME_HOSTS: &[HostDecl] = &[
    HostDecl { name: "__std_time_now_ms", params: &[], ret: Some("int") },
    HostDecl { name: "__std_time_monotonic_ms", params: &[], ret: Some("int") },
    // `await sleep(10)`：定时器，不是 `thread::sleep`（ADR-067 §13）。
    // 返回 `any` —— 运行期是 `Future`，源码里不写这个类型名。
    HostDecl { name: "__std_time_sleep", params: &["int"], ret: Some("any") },
];

#[cfg(feature = "io")]
const IO_HOSTS: &[HostDecl] = &[
    // stdin（ADR-083）：管道用。**没有异步版** —— 从 stdin 读一次就结束的
    // 脚本不需要池线程；而有阻塞风险的是"等待输入"，投到池线程也省不掉。
    HostDecl { name: "__std_io_read_all", params: &[], ret: Some("string") },
    HostDecl { name: "__std_io_read_line", params: &[], ret: Some("string?") },
    HostDecl { name: "__std_io_read_text", params: &["string"], ret: Some("string?") },
    HostDecl { name: "__std_io_write_text", params: &["string", "string"], ret: Some("None") },
    HostDecl { name: "__std_io_append_text", params: &["string", "string"], ret: Some("None") },
    HostDecl { name: "__std_io_exists", params: &["string"], ret: Some("bool") },
    HostDecl { name: "__std_io_list_dir", params: &["string"], ret: Some("array<string>") },
    // 破坏性操作（ADR-081）：删、改名、建目录。**默认就不该给脚本**的是
    // "能删任意文件"，但既然 `write_text` 已经能覆盖任意文件，把这三个
    // 留成"宿主自己注册"只提高了使用门槛、没有提高安全性。
    HostDecl { name: "__std_io_remove", params: &["string"], ret: Some("None") },
    HostDecl { name: "__std_io_rename", params: &["string", "string"], ret: Some("None") },
    HostDecl { name: "__std_io_mkdir", params: &["string"], ret: Some("None") },
    // 异步版（ADR-068）：返回 `any`（运行期是 `Future`），`await` 之后拿到
    // 与同步版同样的类型。同一条磁盘操作，跑在池线程上。
    HostDecl { name: "__std_io_read_text_async", params: &["string"], ret: Some("any") },
    HostDecl {
        name: "__std_io_write_text_async",
        params: &["string", "string"],
        ret: Some("any"),
    },
    HostDecl {
        name: "__std_io_append_text_async",
        params: &["string", "string"],
        ret: Some("any"),
    },
    HostDecl { name: "__std_io_exists_async", params: &["string"], ret: Some("any") },
    HostDecl { name: "__std_io_list_dir_async", params: &["string"], ret: Some("any") },
    HostDecl { name: "__std_io_remove_async", params: &["string"], ret: Some("any") },
    HostDecl {
        name: "__std_io_rename_async",
        params: &["string", "string"],
        ret: Some("any"),
    },
    HostDecl { name: "__std_io_mkdir_async", params: &["string"], ret: Some("any") },
];

#[cfg(feature = "thread")]
const THREAD_HOSTS: &[HostDecl] = &[
    HostDecl { name: "__std_thread_spawn", params: &["any", "array"], ret: Some("any") },
    HostDecl { name: "__std_thread_join", params: &["any"], ret: Some("any") },
];

/// 宿主函数名 → (接收者类型, 方法名)（`__std_string_split` → `("string", "split")`）。
///
/// 显式一张表，不靠名字末段猜：`__std_string_starts_with` 末段是 `with`，
/// `__std_string_index_of` 是 `of`。`join` 的接收者是**数组**（`parts.join("-")`），
/// 其余都在字符串上。`None` = 这个函数没有方法形式。
#[cfg(feature = "string")]
fn string_method_of(host: &str) -> Option<(&'static str, &'static str)> {
    Some(match host {
        "__std_string_split" => ("string", "split"),
        "__std_string_join" => ("array", "join"),
        "__std_string_trim" => ("string", "trim"),
        "__std_string_starts_with" => ("string", "starts_with"),
        "__std_string_ends_with" => ("string", "ends_with"),
        "__std_string_contains" => ("string", "contains"),
        "__std_string_index_of" => ("string", "index_of"),
        "__std_string_replace" => ("string", "replace"),
        "__std_string_repeat" => ("string", "repeat"),
        "__std_string_to_upper" => ("string", "to_upper"),
        "__std_string_to_lower" => ("string", "to_lower"),
        "__std_string_parse_int" => ("string", "parse_int"),
        "__std_string_parse_float" => ("string", "parse_float"),
        "__std_string_len" => ("string", "len"),
        "__std_string_substr" => ("string", "substr"),
        "__std_string_split_lines" => ("string", "split_lines"),
        "__std_string_count" => ("string", "count"),
        _ => return None,
    })
}

/// 不挂在任何 feature 下的一组：`int` / `float` 上的方法、`array.slice`
/// 与 `std.path`（ADR-043、ADR-081）。
///
/// 不设 feature 的理由：这几个是"语言基本盘"而不是可选能力 —— `x.abs()` 在
/// 任何构建里都该能写。挂成 feature 的话，`--no-default-features` 之后就只剩
/// `math::abs(x)` 一种写法，同一门语言两副脸。
const CORE_HOSTS: &[HostDecl] = &[
    HostDecl { name: "__std_int_abs", params: &["int"], ret: Some("int") },
    HostDecl { name: "__std_int_clamp", params: &["int", "int", "int"], ret: Some("int") },
    HostDecl { name: "__std_int_min", params: &["int", "int"], ret: Some("int") },
    HostDecl { name: "__std_int_max", params: &["int", "int"], ret: Some("int") },
    HostDecl { name: "__std_int_to_string", params: &["int"], ret: Some("string") },
    HostDecl { name: "__std_int_to_float", params: &["int"], ret: Some("float") },
    // `float` 上的方法：`1.5.abs()` 和 `x.abs()` 是同一门语言的两半，一边开会
    // 一边关就变成"同一段代码换个构建就编译不过"。这里只有 f64 自带的东西。
    HostDecl { name: "__std_float_abs", params: &["float"], ret: Some("float") },
    HostDecl { name: "__std_float_floor", params: &["float"], ret: Some("float") },
    HostDecl { name: "__std_float_ceil", params: &["float"], ret: Some("float") },
    HostDecl { name: "__std_float_round", params: &["float"], ret: Some("float") },
    HostDecl { name: "__std_float_sqrt", params: &["float"], ret: Some("float") },
    HostDecl { name: "__std_float_min", params: &["float", "float"], ret: Some("float") },
    HostDecl { name: "__std_float_max", params: &["float", "float"], ret: Some("float") },
    // `x.clamp(0.0, 1.0)`：和 `int.clamp` 对称。没有它，"把比例夹进 0..1"
    // 这种最常写的三行就得手写 if，而 `float` 是内建类型、`int` 有这个方法。
    HostDecl { name: "__std_float_clamp", params: &["float", "float", "float"], ret: Some("float") },
    HostDecl { name: "__std_float_to_int", params: &["float"], ret: Some("int") },
    HostDecl { name: "__std_float_to_string", params: &["float"], ret: Some("string") },
    // 切片是**新数组**，不是视图：语言里没有引用语义（`array` 是值语义的
    // 宿主对象），开一个视图会引出"改了切片原数组也变"的意外。
    HostDecl { name: "__std_array_slice", params: &["array", "int", "int"], ret: Some("array") },
    // `std.path`（ADR-081）：**只看字符串，不碰文件系统**。所以它们进
    // `CORE_HOSTS` 而不是 `io` —— 拆个路径不该需要"能读写本机文件"的授权。
    HostDecl { name: "__std_path_join", params: &["string", "string"], ret: Some("string") },
    HostDecl { name: "__std_path_file_name", params: &["string"], ret: Some("string?") },
    HostDecl { name: "__std_path_parent", params: &["string"], ret: Some("string?") },
    HostDecl { name: "__std_path_ext", params: &["string"], ret: Some("string?") },
    HostDecl { name: "__std_path_stem", params: &["string"], ret: Some("string?") },
    HostDecl { name: "__std_path_is_absolute", params: &["string"], ret: Some("bool") },
    HostDecl { name: "__std_path_separator", params: &[], ret: Some("string") },
];

/// `std.env` / `std.process`（ADR-083）：**脚本当命令行工具用**的最小条件。
///
/// **默认关，`host-env` 打开。** 判据是"是不是宿主能力"，不是"碰不碰文件系统"：
///
/// - `env::args()` 读的是宿主进程的命令行；
/// - `env::var()` 读的是宿主进程的环境；
/// - `env::cwd()` 是文件系统上的一个坐标 —— 它跟 `path::join` 拼出绝对路径
///   就能交给 `io`，所以 `env` 本来就是 `io` 的前置侦察；
/// - `env::script_path()` 是宿主主动交底的信息；
/// - `process::exit()` 改的是宿主进程的状态。
///
/// ADR-081/083 把它们放进 `CORE_HOSTS` 的理由是"不碰文件系统"。那条判据只
/// 覆盖了一层，而"脚本跑在别人的进程里"对 `env::var` 成立的程度和对
/// `io::read_text` 一样。嵌进游戏引擎的脚本一样都不该有：引擎不需要脚本自己
/// 去问表、自己退进程。
///
/// 对 `wasm32-unknown-unknown` 也是必须的：`cwd()` 在那里必然抛错，
/// `args()` 静默返回空数组 —— 后者错得无声，比报错更糟。
#[cfg(feature = "host-env")]
const HOST_ENV_HOSTS: &[HostDecl] = &[
    HostDecl { name: "__std_env_args", params: &[], ret: Some("array<string>") },
    HostDecl { name: "__std_env_var", params: &["string"], ret: Some("string?") },
    HostDecl { name: "__std_env_cwd", params: &[], ret: Some("string") },
    // 脚本自己的位置：宿主交底就给它，没交底给 `None`（不是空串 —— 空串是
    // 一个看起来合法、用起来必错的路径）。
    HostDecl { name: "__std_env_script_path", params: &[], ret: Some("string?") },
    HostDecl { name: "__std_process_exit", params: &["int"], ret: Some("None") },
];

/// `__std_int_abs` → `("int", "abs")`，`__std_array_slice` → `("array", "slice")`。
fn core_method_of(host: &str) -> Option<(&'static str, &'static str)> {
    Some(match host {
        "__std_int_abs" => ("int", "abs"),
        "__std_int_clamp" => ("int", "clamp"),
        "__std_int_min" => ("int", "min"),
        "__std_int_max" => ("int", "max"),
        "__std_int_to_string" => ("int", "to_string"),
        "__std_int_to_float" => ("int", "to_float"),
        "__std_float_abs" => ("float", "abs"),
        "__std_float_floor" => ("float", "floor"),
        "__std_float_ceil" => ("float", "ceil"),
        "__std_float_round" => ("float", "round"),
        "__std_float_sqrt" => ("float", "sqrt"),
        "__std_float_min" => ("float", "min"),
        "__std_float_max" => ("float", "max"),
        "__std_float_clamp" => ("float", "clamp"),
        "__std_float_to_int" => ("float", "to_int"),
        "__std_float_to_string" => ("float", "to_string"),
        "__std_array_slice" => ("array", "slice"),
        _ => return None,
    })
}

/// 这一版启用了哪些宿主函数。CLI 用它逐个 `Compiler::with_host`。
pub fn hosts() -> Vec<&'static HostDecl> {
    let mut v: Vec<&'static HostDecl> = Vec::new();
    v.extend(CORE_HOSTS.iter());
    #[cfg(feature = "host-env")]
    v.extend(HOST_ENV_HOSTS.iter());
    v.extend(MATH_HOSTS.iter());
    #[cfg(feature = "string")]
    v.extend(STRING_HOSTS.iter());
    #[cfg(feature = "std-time")]
    v.extend(TIME_HOSTS.iter());
    #[cfg(feature = "io")]
    v.extend(IO_HOSTS.iter());
    #[cfg(feature = "thread")]
    v.extend(THREAD_HOSTS.iter());
    v
}

/// 把签名写进外部符号表：编译期认得这些名字，并能检查实参类型。
pub fn declare(ext: &mut ExternalSymbols) {
    for h in hosts() {
        ext.declare_host_fn_full(h.name, h.params, h.ret);
    }
    // 内建类型的方法形式：宿主函数那条是完整签名（含接收者），这条去掉
    // 接收者那一位 —— 方法调用点只写显式参数。两条并列存在，互不覆盖。
    for h in CORE_HOSTS {
        if let Some((ty, m)) = core_method_of(h.name) {
            ext.declare_builtin_method(ty, m, &h.params[1..], h.ret);
        }
    }
    // `string` 的方法形式（`s.split(",")`）。`params` 去掉接收者那一位 ——
    // 方法调用点只写显式参数。宿主函数那条声明是完整签名（含接收者），
    // 两条并列存在，互不覆盖。
    #[cfg(feature = "string")]
    for h in STRING_HOSTS {
        if let Some((ty, m)) = string_method_of(h.name) {
            let rest = &h.params[1..];
            ext.declare_builtin_method(ty, m, rest, h.ret);
        }
    }
}

/// 把实现挂到 VM 上。**必须在编译之后**——编译产物只记名字，实现随时可换。
pub fn install(vm: &mut Vm) {
    install_core(vm);
    #[cfg(feature = "host-env")]
    install_env(vm);
    #[cfg(feature = "host-env")]
    install_process(vm);
    install_math(vm);
    #[cfg(feature = "string")]
    install_string(vm);
    #[cfg(feature = "std-time")]
    install_time(vm);
    #[cfg(feature = "io")]
    install_io(vm);
    // 池只建一份，两个 feature 共用（谁先要谁不重复起线程）。
    #[cfg(any(feature = "thread", feature = "io"))]
    let pool = thread::Pool::new();
    #[cfg(feature = "io")]
    install_io_async(vm, &pool);
    #[cfg(feature = "thread")]
    thread::install(vm, pool);
}

// ---------------------------------------------------------------- 辅助

/// 实参类型不对。编译期应该已经拦住，走到这里是 `any` 值在偷偷越界。
fn mismatch(name: &str, want: &str, v: &Value) -> RuaError {
    let got = format!("{:?}", v.kind()).to_lowercase();
    RuaError::new(
        ErrorKind::TypeMismatch,
        format!("`{name}` takes {want}, found {got}"),
        Span::empty(),
    )
}

fn need_str(vm: &Vm, name: &str, v: &Value) -> Result<String, RuaError> {
    vm.host_text(v)
        .map(|s| s.to_string())
        .ok_or_else(|| mismatch(name, "string", v))
}

fn need_int(name: &str, v: &Value) -> Result<i64, RuaError> {
    match v {
        Value::Int(i) => Ok(*i),
        _ => Err(mismatch(name, "int", v)),
    }
}

/// `float` 实参。`float` 的方法形式是语言基本盘，和 `int` 的方法同一条线
/// （CORE_HOSTS），不由任何 feature 控制 —— 否则 `1.5.abs()` 会变成"换个构建
/// 就编译不过"。
fn need_float(name: &str, v: &Value) -> Result<f64, RuaError> {
    match v {
        Value::Float(f) => Ok(*f),
        _ => Err(mismatch(name, "float", v)),
    }
}

fn need_number(name: &str, v: &Value) -> Result<f64, RuaError> {
    match v {
        Value::Int(i) => Ok(*i as f64),
        Value::Float(f) => Ok(*f),
        _ => Err(mismatch(name, "number", v)),
    }
}

/// `string.repeat` 的结果上限。不是性能选项，是防 OOM：
/// `"x".repeat(1 << 40)` 会先把进程吃掉再报错。
#[cfg(feature = "string")]
const REPEAT_LIMIT: u64 = 64 * 1024 * 1024;

// ---------------------------------------------------------------- 核心方法

/// `int` 上的方法与 `array.slice`（ADR-043）。
///
/// 挂法和 `install_string` 一样：一份实现两个入口（`__std_int_abs` 宿主函数名
/// + `int` 上的 `abs` 类型方法）。`int` 的方法不是给语言加语法糖 ——
/// `x.abs()` 比 `math::abs(x)` 少一次模块导入，链式调用（`n.clamp(0, 255)
/// .to_string()`）才写得顺。
fn install_core(vm: &mut Vm) {
    fn both(vm: &mut Vm, host: &'static str, method: &'static str, f: HostFn) {
        let (ty, name) = core_method_of(host).expect("every entry in CORE_HOSTS should have a method form");
        debug_assert_eq!(name, method, "the method name for `{host}` disagrees between the two tables");
        let arity = CORE_HOSTS
            .iter()
            .find(|h| h.name == host)
            .map(|h| h.params.len().saturating_sub(1))
            .unwrap_or(0);
        vm.register_rc(host, f.clone());
        vm.register_type_method(ty, name, arity, f);
    }

    both(
        vm,
        "__std_int_abs",
        "abs",
        Rc::new(|_vm: &mut Vm, args: &[Value]| {
            let x = need_int("int.abs", &args[0])?;
            // `i64::MIN` 没有对应的正数 —— 和算术溢出一个口径（ADR-033），
            // 不给一个"看着像对的"负数。
            x.checked_abs().map(Value::Int).ok_or_else(|| {
                RuaError::new(
                    ErrorKind::Overflow,
                    format!("`({x}).abs()` is outside the 64-bit integer range"),
                    Span::empty(),
                )
            })
        }),
    );

    both(
        vm,
        "__std_int_clamp",
        "clamp",
        Rc::new(|_vm: &mut Vm, args: &[Value]| {
            let x = need_int("int.clamp", &args[0])?;
            let lo = need_int("int.clamp", &args[1])?;
            let hi = need_int("int.clamp", &args[2])?;
            // 下界大于上界是**写错了**，不是"夹不出来"：静默返回 lo 会把一个
            // 参数颠倒的 bug 变成一个合法值（同 ADR-032 的饱和取舍）。
            if lo > hi {
                return Err(RuaError::new(
                    ErrorKind::TypeMismatch,
                    format!("the lower bound of `int.clamp({lo}, {hi})` cannot exceed the upper bound"),
                    Span::empty(),
                ));
            }
            Ok(Value::Int(x.clamp(lo, hi)))
        }),
    );

    both(
        vm,
        "__std_int_min",
        "min",
        Rc::new(|_vm: &mut Vm, args: &[Value]| {
            let x = need_int("int.min", &args[0])?;
            let y = need_int("int.min", &args[1])?;
            Ok(Value::Int(x.min(y)))
        }),
    );

    both(
        vm,
        "__std_int_max",
        "max",
        Rc::new(|_vm: &mut Vm, args: &[Value]| {
            let x = need_int("int.max", &args[0])?;
            let y = need_int("int.max", &args[1])?;
            Ok(Value::Int(x.max(y)))
        }),
    );

    both(
        vm,
        "__std_int_to_string",
        "to_string",
        Rc::new(|vm: &mut Vm, args: &[Value]| {
            let x = need_int("int.to_string", &args[0])?;
            Ok(vm.host_string(&x.to_string()))
        }),
    );

    both(
        vm,
        "__std_int_to_float",
        "to_float",
        Rc::new(|_vm: &mut Vm, args: &[Value]| {
            let x = need_int("int.to_float", &args[0])?;
            // 超出 f64 精确表示的范围也不报错：`int → float` 本来就会丢精度，
            // 这和 `float → int` 的截断不同 —— 后者才是"悄悄改值"。
            Ok(Value::Float(x as f64))
        }),
    );

    // ---- `float` 上的方法（与 int 的那组同一套机制，见 CORE_HOSTS）
    //
    // 为什么要有：`math::abs(x)` 每次都得先 `use std::math`，而 float 是
    // 语言内建类型 —— "内建类型连一个方法都没有"是明显的凹陷。这里只放
    // f64 自带的东西，取整口径与 `math::*` 一致（`round` 是"四舍五入远离零"，
    // 与 Rust 的 `f64::round` 同源，不另立一套）。
    both(
        vm,
        "__std_float_abs",
        "abs",
        Rc::new(|_vm: &mut Vm, args: &[Value]| {
            Ok(Value::Float(need_float("float.abs", &args[0])?.abs()))
        }),
    );

    both(
        vm,
        "__std_float_floor",
        "floor",
        Rc::new(|_vm: &mut Vm, args: &[Value]| {
            Ok(Value::Float(need_float("float.floor", &args[0])?.floor()))
        }),
    );

    both(
        vm,
        "__std_float_ceil",
        "ceil",
        Rc::new(|_vm: &mut Vm, args: &[Value]| {
            Ok(Value::Float(need_float("float.ceil", &args[0])?.ceil()))
        }),
    );

    both(
        vm,
        "__std_float_round",
        "round",
        Rc::new(|_vm: &mut Vm, args: &[Value]| {
            Ok(Value::Float(need_float("float.round", &args[0])?.round()))
        }),
    );

    // 负数的 `sqrt` 给 NaN，不报错 —— 与 `math::sqrt` 一个口径：
    // 这是 IEEE 的取值，不是"用错了接口"。
    both(
        vm,
        "__std_float_sqrt",
        "sqrt",
        Rc::new(|_vm: &mut Vm, args: &[Value]| {
            Ok(Value::Float(need_float("float.sqrt", &args[0])?.sqrt()))
        }),
    );

    both(
        vm,
        "__std_float_min",
        "min",
        Rc::new(|_vm: &mut Vm, args: &[Value]| {
            let x = need_float("float.min", &args[0])?;
            let y = need_float("float.min", &args[1])?;
            Ok(Value::Float(x.min(y)))
        }),
    );

    both(
        vm,
        "__std_float_max",
        "max",
        Rc::new(|_vm: &mut Vm, args: &[Value]| {
            let x = need_float("float.max", &args[0])?;
            let y = need_float("float.max", &args[1])?;
            Ok(Value::Float(x.max(y)))
        }),
    );

    // 与 `int.clamp` 同一条取舍：下界大于上界是**写错了**，静默夹一个值会
    // 把参数颠倒的 bug 变成一个合法数（ADR-032 的饱和取舍）。
    both(
        vm,
        "__std_float_clamp",
        "clamp",
        Rc::new(|_vm: &mut Vm, args: &[Value]| {
            let x = need_float("float.clamp", &args[0])?;
            let lo = need_float("float.clamp", &args[1])?;
            let hi = need_float("float.clamp", &args[2])?;
            if lo > hi {
                return Err(RuaError::new(
                    ErrorKind::TypeMismatch,
                    format!("the lower bound of `float.clamp({lo}, {hi})` cannot exceed the upper bound"),
                    Span::empty(),
                ));
            }
            Ok(Value::Float(x.clamp(lo, hi)))
        }),
    );

    // 截断（向零取整），和 `to_int(x)` 一致：`2.7.to_int()` 是 2，`-2.7` 是 -2。
    // 不做"四舍五入"—— 那是 `round` 的事，两个名字不能干同一件事。
    both(
        vm,
        "__std_float_to_int",
        "to_int",
        Rc::new(|_vm: &mut Vm, args: &[Value]| {
            let x = need_float("float.to_int", &args[0])?;
            Ok(Value::Int(x as i64))
        }),
    );

    // 和 `print` 同一套格式：整数值得打成 `3` 而不是 `3.0`（`fmt_float` 在
    // `rua-vm` 里，`print` 也走它）—— 两处各写一份迟早会不一致。
    both(
        vm,
        "__std_float_to_string",
        "to_string",
        Rc::new(|vm: &mut Vm, args: &[Value]| {
            let x = need_float("float.to_string", &args[0])?;
            Ok(vm.host_string(&rua_vm::fmt_float(x)))
        }),
    );

    both(
        vm,
        "__std_array_slice",
        "slice",
        Rc::new(|vm: &mut Vm, args: &[Value]| {
            let start = need_int("array.slice", &args[1])?;
            let count = need_int("array.slice", &args[2])?;
            if start < 0 || count < 0 {
                return Err(RuaError::new(
                    ErrorKind::TypeMismatch,
                    format!("neither index of `array.slice({start}, {count})` may be negative"),
                    Span::empty(),
                ));
            }
            // 先把子区间**拷出来**再碰 `vm`：`host_array_get` 借的是 `vm`，
            // 而 `host_array` 要 `&mut vm`。`Value` 是 16 字节的标签，克隆很便宜。
            let picked: Vec<Value> = match vm.host_array_get(&args[0]) {
                Some(items) => items
                    .iter()
                    .skip(start as usize)
                    .take(count as usize)
                    .cloned()
                    .collect(),
                None => return Err(mismatch("array.slice", "array", &args[0])),
            };
            Ok(vm.host_array(picked))
        }),
    );

    install_path(vm);
}

// ---------------------------------------------------------------- std.env / std.process

/// `std.env`（ADR-083）：读宿主进程给的那几样东西。
///
/// 没有这个模块的时候，脚本只能靠写死的绝对路径干活、也拿不到命令行参数。
/// 但它**是宿主能力**：`args` 是宿主进程的命令行、`var` 是宿主进程的环境、
/// `cwd` 是文件系统上的坐标。所以挂在 `host-env` 下，默认不给。
#[cfg(feature = "host-env")]
fn install_env(vm: &mut Vm) {
    vm.register("__std_env_args", |vm: &mut Vm, _args: &[Value]| {
        // 先拷一份 `argv`：要一边读 VM、一边往它堆上分配
        let argv: Vec<String> = vm.argv().to_vec();
        let items: Vec<Value> = argv.iter().map(|s| vm.host_string(s)).collect();
        Ok(vm.host_array(items))
    });

    // 环境变量不存在给 `None`，不当错误："没配就用默认值"是正常分支。
    vm.register("__std_env_var", |vm: &mut Vm, args: &[Value]| {
        let name = need_str(vm, "env.var", &args[0])?;
        Ok(match std::env::var(&name) {
            Ok(v) => vm.host_string(&v),
            Err(_) => Value::None,
        })
    });

    vm.register("__std_env_cwd", |vm: &mut Vm, _args: &[Value]| {
        // 取不到当前目录（比如目录已被删）就报错：返回一个假路径更糟
        let d = std::env::current_dir().map_err(|e| {
            RuaError::new(
                ErrorKind::HostError,
                format!("`env.cwd` failed: {e}"),
                Span::empty(),
            )
        })?;
        Ok(vm.host_string(&d.to_string_lossy()))
    });

    vm.register("__std_env_script_path", |vm: &mut Vm, _args: &[Value]| {
        // 先拷出来：`host_string` 要 `&mut vm`，而 `script_path()` 借的是 `&vm`
        let path = vm.script_path().map(str::to_string);
        match path {
            Some(p) => Ok(vm.host_string(&p)),
            None => Ok(Value::None),
        }
    });
}

/// `std.process`（ADR-083）：只为了"脚本当命令行工具"能向 shell 表达失败。
///
/// 和 `env` 分开挂：`env` 是读，`exit` 是**改宿主进程状态**，两者的授权等级
/// 不同，将来要给"只读环境、不许退出"的宿主留一个口子。
#[cfg(feature = "host-env")]
fn install_process(vm: &mut Vm) {
    vm.register("__std_process_exit", |vm: &mut Vm, args: &[Value]| {
        let code = need_int("process.exit", &args[0])?;
        // 先落到 VM 上（不杀进程，见 Vm::exit_code 的说明），再用一个错误把
        // 整个调用栈展开掉 —— 没有 `try`，错误就是这个语言里唯一能"往上一路
        // 弹到底"的通道。`Vm::call` 到顶层会把它折成正常返回。
        vm.request_exit(code.clamp(0, 255) as i32);
        Err(RuaError::new(
            ErrorKind::HostError,
            "`process.exit`: early exit".to_string(),
            Span::empty(),
        ))
    });
}

// ---------------------------------------------------------------- std.path

/// `std.path` 的字符串规则（ADR-081）。
///
/// 分隔符 `/` 和 `\` **都认**；返回的路径跟着输入的风格走（`a` 里用 `\`
/// 就用 `\`，否则用 `/`）。不消解 `..` / `.` —— 那要先知道"相对于谁"。
fn path_sep_of(s: &str) -> &'static str {
    // 纯盘符（`C:`）补 `\`：`join("C:", "a")` 该给 `C:\a`（盘符根下的 a），
    // 而不是 `C:/a`。后者在 Windows 上虽然也指根，但和"盘符相对路径"（`C:a`）
    // 只差一个字符，脚本作者读不出区别 —— 收敛到 `C:\` 这一种写法（ADR-084）。
    if is_drive_prefix(s) {
        return "\\";
    }
    if s.contains('\\') && !s.contains('/') {
        "\\"
    } else {
        "/"
    }
}

/// `"C:"` / `"c:"` —— 盘符前缀（两个 ASCII 字符，不含分隔符）。
fn is_drive_prefix(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

/// 去掉末尾的分隔符（根 `/` 除外）。`"a/b/"` → `"a/b"`。
fn trim_tail(s: &str) -> &str {
    let t = s.trim_end_matches(['/', '\\']);
    if t.is_empty() { s } else { t }
}

fn path_file_name(p: &str) -> Option<&str> {
    let t = trim_tail(p);
    let cut = t.rfind(['/', '\\']).map(|i| i + 1).unwrap_or(0);
    let name = &t[cut..];
    // `"C:\\"` 去尾分隔符之后只剩 `"C:"` —— 那是**根**，不是文件名。
    // 不特判的话 `file_name("C:\\")` 会给出 `"C:"`，脚本拿它当文件名去拼路径
    // 就得到 `C:x` 这种"盘符相对路径"（ADR-084）。
    if name.is_empty() || is_drive_prefix(name) {
        None
    } else {
        Some(name)
    }
}

fn path_parent(p: &str) -> Option<&str> {
    let t = trim_tail(p);
    match t.rfind(['/', '\\']) {
        // 根：`"/a"` 的父目录是 `"/"`
        Some(0) => Some(&t[..1]),
        // 盘符根：`"C:\\a"` 的父目录是 `"C:\\"`，**必须带分隔符**。
        // 给 `"C:"` 的话，下一次 `join("C:", "b")` 的语义就变了（ADR-084）。
        Some(2) if is_drive_prefix(&t[..2]) => Some(&t[..3]),
        Some(i) => Some(&t[..i]),
        None => None,
    }
}

fn path_ext(p: &str) -> Option<&str> {
    let name = path_file_name(p)?;
    // `.gitignore` 这种点开头的不算扩展名
    match name.rfind('.') {
        Some(i) if i > 0 && i + 1 < name.len() => Some(&name[i + 1..]),
        _ => None,
    }
}

fn path_stem(p: &str) -> Option<&str> {
    let name = path_file_name(p)?;
    match name.rfind('.') {
        Some(i) if i > 0 => Some(&name[..i]),
        _ => Some(name),
    }
}

fn path_is_absolute(p: &str) -> bool {
    let b = p.as_bytes();
    if b.first().is_some_and(|c| *c == b'/' || *c == b'\\') {
        return true;
    }
    // Windows 盘符：`C:` / `c:` 开头就算绝对（`C:foo` 是"盘符相对"，
    // 但把它当绝对更安全 —— 至少脚本不会以为自己在当前目录下）
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

fn install_path(vm: &mut Vm) {
    vm.register("__std_path_join", |vm: &mut Vm, args: &[Value]| {
        let a = need_str(vm, "path.join", &args[0])?;
        let b = need_str(vm, "path.join", &args[1])?;
        // `b` 本身是绝对路径时，`a` 直接被顶掉（和 `Path::join` 同一条）
        if b.is_empty() {
            return Ok(vm.host_string(&a));
        }
        if path_is_absolute(&b) || a.is_empty() {
            return Ok(vm.host_string(&b));
        }
        let sep = path_sep_of(&a);
        let head = a.trim_end_matches(['/', '\\']);
        let out = format!("{head}{sep}{b}");
        Ok(vm.host_string(&out))
    });

    vm.register("__std_path_file_name", |vm: &mut Vm, args: &[Value]| {
        let p = need_str(vm, "path.file_name", &args[0])?;
        Ok(match path_file_name(&p) {
            Some(n) => vm.host_string(n),
            None => Value::None,
        })
    });

    vm.register("__std_path_parent", |vm: &mut Vm, args: &[Value]| {
        let p = need_str(vm, "path.parent", &args[0])?;
        Ok(match path_parent(&p) {
            Some(n) => vm.host_string(n),
            None => Value::None,
        })
    });

    vm.register("__std_path_ext", |vm: &mut Vm, args: &[Value]| {
        let p = need_str(vm, "path.ext", &args[0])?;
        Ok(match path_ext(&p) {
            Some(n) => vm.host_string(n),
            None => Value::None,
        })
    });

    vm.register("__std_path_stem", |vm: &mut Vm, args: &[Value]| {
        let p = need_str(vm, "path.stem", &args[0])?;
        Ok(match path_stem(&p) {
            Some(n) => vm.host_string(n),
            None => Value::None,
        })
    });

    vm.register("__std_path_is_absolute", |vm: &mut Vm, args: &[Value]| {
        let p = need_str(vm, "path.is_absolute", &args[0])?;
        Ok(Value::Bool(path_is_absolute(&p)))
    });

    vm.register("__std_path_separator", |vm: &mut Vm, _args: &[Value]| {
        Ok(vm.host_string(std::path::MAIN_SEPARATOR_STR))
    });
}

// ---------------------------------------------------------------- std.math

fn install_math(vm: &mut Vm) {
    // `sqrt(-1)` 给 `NaN` 而不是报错：IEEE 的语义就是 NaN，脚本侧用
    // `x != x` 判它。要"非法输入就中断"的语义是业务判断，该写在脚本里。
    vm.register("__std_math_sqrt", |_vm: &mut Vm, args: &[Value]| {
        Ok(Value::Float(need_float("math.sqrt", &args[0])?.sqrt()))
    });
    vm.register("__std_math_pow", |_vm: &mut Vm, args: &[Value]| {
        let x = need_float("math.pow", &args[0])?;
        let y = need_float("math.pow", &args[1])?;
        Ok(Value::Float(x.powf(y)))
    });
    vm.register("__std_math_floor", |_vm: &mut Vm, args: &[Value]| {
        Ok(Value::Float(need_float("math.floor", &args[0])?.floor()))
    });
    vm.register("__std_math_ceil", |_vm: &mut Vm, args: &[Value]| {
        Ok(Value::Float(need_float("math.ceil", &args[0])?.ceil()))
    });
    vm.register("__std_math_round", |_vm: &mut Vm, args: &[Value]| {
        Ok(Value::Float(need_float("math.round", &args[0])?.round()))
    });
    // 绝对值保留数值种类。`i64::MIN` 没有对应的正数——checked，和算术溢出
    // 一个口径（ADR-033）。
    vm.register("__std_math_abs", |_vm: &mut Vm, args: &[Value]| {
        match &args[0] {
            Value::Int(i) => match i.checked_abs() {
                Some(n) => Ok(Value::Int(n)),
                None => Err(RuaError::new(
                    ErrorKind::Overflow,
                    format!("`math.abs({i})` is outside the 64-bit integer range"),
                    Span::empty(),
                )),
            },
            Value::Float(f) => Ok(Value::Float(f.abs())),
            other => Err(mismatch("math.abs", "number", other)),
        }
    });
    // `min` / `max`：两个都是 `int` 就留在整数域（超过 2^53 的整数转 `f64`
    // 会丢精度，`min(9007199254740993, 9007199254740992)` 必须答对）；
    // 任一侧是 `float` 才提升 —— 和 `abs` 同一个"保留数值种类"的原则。
    vm.register("__std_math_min", |_vm: &mut Vm, args: &[Value]| {
        match (&args[0], &args[1]) {
            (Value::Int(a), Value::Int(b)) => Ok(Value::Int((*a).min(*b))),
            _ => {
                let a = need_number("math.min", &args[0])?;
                let b = need_number("math.min", &args[1])?;
                Ok(Value::Float(a.min(b)))
            }
        }
    });
    vm.register("__std_math_max", |_vm: &mut Vm, args: &[Value]| {
        match (&args[0], &args[1]) {
            (Value::Int(a), Value::Int(b)) => Ok(Value::Int((*a).max(*b))),
            _ => {
                let a = need_number("math.max", &args[0])?;
                let b = need_number("math.max", &args[1])?;
                Ok(Value::Float(a.max(b)))
            }
        }
    });
    vm.register("__std_math_pi", |_vm: &mut Vm, _args: &[Value]| {
        Ok(Value::Float(std::f64::consts::PI))
    });
}

// ---------------------------------------------------------------- std.string

#[cfg(feature = "string")]
fn install_string(vm: &mut Vm) {
    // 同一份实现挂两处：宿主函数（`string::split(s, ",")`）与类型方法
    // （`s.split(",")`）。VM 调方法时把接收者塞进 `args[0]`，两者签名一样，
    // 所以不写第二遍。arity 从 `STRING_HOSTS` 推，不手写（少一个就是越界 panic）。
    // `method` 只用来断言表一致 —— 接收者类型由 `string_method_of` 决定
    // （`join` 挂在 array 上）。
    fn both(vm: &mut Vm, host: &'static str, method: &'static str, f: HostFn) {
        let (ty, name) = string_method_of(host).expect("every entry in STRING_HOSTS should have a method form");
        debug_assert_eq!(name, method, "the method name for `{host}` disagrees between the two tables");
        let arity = STRING_HOSTS
            .iter()
            .find(|h| h.name == host)
            .map(|h| h.params.len().saturating_sub(1))
            .unwrap_or(0);
        vm.register_rc(host, f.clone());
        vm.register_type_method(ty, name, arity, f);
    }

    // 空分隔符按**字符**切：`split("abc", "")` 是 `["a","b","c"]`，
    // 不是 Rust 那个带首尾空串的 `["","a","b","c",""]` —— 后者对脚本
    // 没有用处，还会让 `join` 拼回原串的前提失效。
    both(
        vm,
        "__std_string_split",
        "split",
        Rc::new(|vm: &mut Vm, args: &[Value]| {
            let s = need_str(vm, "string.split", &args[0])?;
            let sep = need_str(vm, "string.split", &args[1])?;
            let parts: Vec<Value> = if sep.is_empty() {
                s.chars().map(|c| vm.host_string(&c.to_string())).collect()
            } else {
                s.split(sep.as_str()).map(|p| vm.host_string(p)).collect()
            };
            Ok(vm.host_array(parts))
        }),
    );

    both(
        vm,
        "__std_string_join",
        "join",
        Rc::new(|vm: &mut Vm, args: &[Value]| {
            // 先复制一份元素：`host_array_get` 借的是 `vm`，循环里还要 `&mut vm`
            // 去 intern 结果。`Value` 只是 16 字节的标签，克隆很便宜。
            let items = match vm.host_array_get(&args[0]) {
                Some(items) => items.to_vec(),
                None => return Err(mismatch("string.join", "array<string>", &args[0])),
            };
            let sep = need_str(vm, "string.join", &args[1])?;
            let mut out = String::new();
            for (i, it) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(&sep);
                }
                let t = vm
                    .host_text(it)
                    .ok_or_else(|| mismatch("string.join", "array<string>", it))?;
                out.push_str(t);
            }
            Ok(vm.host_string(&out))
        }),
    );

    both(
        vm,
        "__std_string_len",
        "len",
        Rc::new(|vm: &mut Vm, args: &[Value]| {
            let s = need_str(vm, "string.len", &args[0])?;
            // 按字符数，不是字节数：`"中文".len()` 是 2
            Ok(Value::Int(s.chars().count() as i64))
        }),
    );

    both(
        vm,
        "__std_string_substr",
        "substr",
        Rc::new(|vm: &mut Vm, args: &[Value]| {
            let s = need_str(vm, "string.substr", &args[0])?;
            let start = need_int("string.substr", &args[1])?;
            let count = need_int("string.substr", &args[2])?;
            if start < 0 || count < 0 {
                return Err(RuaError::new(
                    ErrorKind::TypeMismatch,
                    format!("neither index of `string.substr({start}, {count})` may be negative"),
                    Span::empty(),
                ));
            }
            // 越界按 Python 的切片口径**截断**，不报错：`substr(2, 99)` 就是
            // "从第 2 个字符到结尾"。报错会让调用方到处写边界判断。
            let t: String = s
                .chars()
                .skip(start as usize)
                .take(count as usize)
                .collect();
            Ok(vm.host_string(&t))
        }),
    );

    both(
        vm,
        "__std_string_split_lines",
        "split_lines",
        Rc::new(|vm: &mut Vm, args: &[Value]| {
            let s = need_str(vm, "string.split_lines", &args[0])?;
            // 口径（ADR-044）：
            // - `\n` 分行，行尾的 `\r` 去掉（CRLF 读文件最常见）
            // - 结尾的那个 `\n` 不再多产生一个空行（`"a\n"` 是 1 行）
            // - 空串是 **0 行**，不是 `[""]`：`for line in "".split_lines()`
            //   该什么都不做
            // - 单独一个 `\r`（老 Mac）不当分隔符：现在没有这种文件
            if s.is_empty() {
                return Ok(vm.host_array(Vec::new()));
            }
            let mut parts: Vec<&str> = s.split('\n').collect();
            if s.ends_with('\n') {
                parts.pop();
            }
            let out: Vec<Value> = parts
                .into_iter()
                .map(|p| vm.host_string(p.strip_suffix('\r').unwrap_or(p)))
                .collect();
            Ok(vm.host_array(out))
        }),
    );

    both(
        vm,
        "__std_string_trim",
        "trim",        Rc::new(|vm: &mut Vm, args: &[Value]| {
            let s = need_str(vm, "string.trim", &args[0])?;
            let t = s.trim().to_string();
            Ok(vm.host_string(&t))
        }),
    );

    both(
        vm,
        "__std_string_starts_with",
        "starts_with",
        Rc::new(|vm: &mut Vm, args: &[Value]| {
            let s = need_str(vm, "string.starts_with", &args[0])?;
            let p = need_str(vm, "string.starts_with", &args[1])?;
            Ok(Value::Bool(s.starts_with(p.as_str())))
        }),
    );

    both(
        vm,
        "__std_string_ends_with",
        "ends_with",
        Rc::new(|vm: &mut Vm, args: &[Value]| {
            let s = need_str(vm, "string.ends_with", &args[0])?;
            let p = need_str(vm, "string.ends_with", &args[1])?;
            Ok(Value::Bool(s.ends_with(p.as_str())))
        }),
    );

    both(
        vm,
        "__std_string_contains",
        "contains",
        Rc::new(|vm: &mut Vm, args: &[Value]| {
            let s = need_str(vm, "string.contains", &args[0])?;
            let p = need_str(vm, "string.contains", &args[1])?;
            Ok(Value::Bool(s.contains(p.as_str())))
        }),
    );

    // `count(s, part)`：数出现次数，**不分配**（ADR-086）。
    //
    // 这是 `wc` 那类负载的一处真实差距：`split("x").len()` 会为每一段造一个
    // `String`（20 MB / 50 万行 = 50 万次分配），实测比 CPython 的 `str.count`
    // 慢 5× —— 差的是这个原语，不是执行速度。
    //
    // 空 `part` 给**字符数**，和 `split("")` 的段数一致（那边特意去掉了首尾
    // 空串）：同一个问题不该有两个答案。
    both(
        vm,
        "__std_string_count",
        "count",
        Rc::new(|vm: &mut Vm, args: &[Value]| {
            let s = need_str(vm, "string.count", &args[0])?;
            let p = need_str(vm, "string.count", &args[1])?;
            let n = if p.is_empty() {
                s.chars().count() as i64
            } else {
                s.matches(p.as_str()).count() as i64
            };
            Ok(Value::Int(n))
        }),
    );

    // **字符**下标，不是字节。`"汉字".index_of("字")` 是 1。
    // 泄漏 UTF-8 字节偏移只会写出"中文错位"的 bug。
    both(
        vm,
        "__std_string_index_of",
        "index_of",
        Rc::new(|vm: &mut Vm, args: &[Value]| {
            let s = need_str(vm, "string.index_of", &args[0])?;
            let p = need_str(vm, "string.index_of", &args[1])?;
            let idx = match s.find(p.as_str()) {
                Some(byte) => s[..byte].chars().count() as i64,
                None => -1,
            };
            Ok(Value::Int(idx))
        }),
    );

    both(
        vm,
        "__std_string_replace",
        "replace",
        Rc::new(|vm: &mut Vm, args: &[Value]| {
            let s = need_str(vm, "string.replace", &args[0])?;
            let from = need_str(vm, "string.replace", &args[1])?;
            let to = need_str(vm, "string.replace", &args[2])?;
            let out = s.replace(from.as_str(), to.as_str());
            Ok(vm.host_string(&out))
        }),
    );

    both(
        vm,
        "__std_string_repeat",
        "repeat",
        Rc::new(|vm: &mut Vm, args: &[Value]| {
            let s = need_str(vm, "string.repeat", &args[0])?;
            let n = need_int("string.repeat", &args[1])?;
            if n <= 0 {
                return Ok(vm.host_string(""));
            }
            if (s.len() as u64).saturating_mul(n as u64) > REPEAT_LIMIT {
                return Err(RuaError::new(
                    ErrorKind::HostError,
                    format!(
                        "`string.repeat` would produce more than {} MB",
                        REPEAT_LIMIT / 1024 / 1024
                    ),
                    Span::empty(),
                ));
            }
            let out = s.repeat(n as usize);
            Ok(vm.host_string(&out))
        }),
    );

    both(
        vm,
        "__std_string_to_upper",
        "to_upper",
        Rc::new(|vm: &mut Vm, args: &[Value]| {
            let s = need_str(vm, "string.to_upper", &args[0])?;
            let t = s.to_uppercase();
            Ok(vm.host_string(&t))
        }),
    );

    both(
        vm,
        "__std_string_to_lower",
        "to_lower",
        Rc::new(|vm: &mut Vm, args: &[Value]| {
            let s = need_str(vm, "string.to_lower", &args[0])?;
            let t = s.to_lowercase();
            Ok(vm.host_string(&t))
        }),
    );

    // 解析失败给 `None`：这是**输入**的问题（用户输入、文件内容），不是
    // 程序写错了。前后空白允许——读文件读出来的行几乎总带 `\n` / `\r`。
    both(
        vm,
        "__std_string_parse_int",
        "parse_int",
        Rc::new(|vm: &mut Vm, args: &[Value]| {
            let s = need_str(vm, "string.parse_int", &args[0])?;
            Ok(match s.trim().parse::<i64>() {
                Ok(i) => Value::Int(i),
                Err(_) => Value::None,
            })
        }),
    );

    both(
        vm,
        "__std_string_parse_float",
        "parse_float",
        Rc::new(|vm: &mut Vm, args: &[Value]| {
            let s = need_str(vm, "string.parse_float", &args[0])?;
            Ok(match s.trim().parse::<f64>() {
                Ok(f) => Value::Float(f),
                Err(_) => Value::None,
            })
        }),
    );
}

// ---------------------------------------------------------------- std.time

#[cfg(feature = "std-time")]
fn install_time(vm: &mut Vm) {
    use std::sync::OnceLock;
    use std::time::{Instant, SystemTime, UNIX_EPOCH};

    // 单调时钟的起点。必须固定在一个时刻，否则每次调用都从"现在"起算，
    // 差值恒为 0。
    static START: OnceLock<Instant> = OnceLock::new();

    vm.register("__std_time_now_ms", |_vm: &mut Vm, _args: &[Value]| {
        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        Ok(Value::Int(ms))
    });

    vm.register("__std_time_monotonic_ms", |_vm: &mut Vm, _args: &[Value]| {
        let start = START.get_or_init(Instant::now);
        Ok(Value::Int(start.elapsed().as_millis() as i64))
    });

    // `await sleep(ms)`：只往调度器里放一个定时器就返回，**当场不睡**。
    // 真正的时间流逝发生在"没有别的协程能跑"的时候（`Vm::drive` 的 `next_nap`）。
    // 所以睡的是调度器，不是线程 —— 别的协程在这期间照跑。
    vm.register("__std_time_sleep", |vm: &mut Vm, args: &[Value]| {
        let ms = need_int("time.sleep", &args[0])?;
        Ok(vm.new_timer(ms))
    });
}

/// 文件 IO 的**异步版**（ADR-068）：同一条磁盘操作，丢到池线程上跑。
///
/// 为什么不上 `epoll` / IOCP：文件描述符的"就绪"对普通文件是**恒真**的
/// （读磁盘不会让 fd 变成不可读，只会让线程阻塞在缺页上），真正的非阻塞
/// 文件 IO 要 `io_uring` 或重叠 IO + 完成端口。那是另一档工程，收益只在
/// 海量并发小文件时才显出来。当下要的是"读文件时不挡别的协程"，池线程就够，
/// 而且和 `std.thread` 共用同一套投递机制 —— `await` 那边一行都没改。
///
/// 语义与同步版**逐条对齐**：`read_text` 失败给 `None`；写失败让 `await`
/// 抛"任务失败：…"；`exists` 不抛；`list_dir` 出错给空数组。
#[cfg(feature = "io")]
fn install_io_async(vm: &mut Vm, pool: &Arc<thread::Pool>) {
    use std::fs;

    // 读：失败给 `Wire::None`，`await` 之后就是 `None`。
    let p = Arc::clone(pool);
    vm.register("__std_io_read_text_async", move |vm: &mut Vm, args: &[Value]| {
        let path = need_str(vm, "io.read_text_async", &args[0])?;
        Ok(thread::spawn_blocking(vm, &p, move || {
            Ok(match fs::read_to_string(&path) {
                // 和同步版同一条：BOM 不算内容（ADR-084）
                Ok(s) => Wire::Str(strip_utf8_bom(&s).to_string()),
                Err(_) => Wire::None,
            })
        }))
    });

    // 写：失败让 `await` 抛错（和同步版一样，写不进去不是能静默的事）。
    let p = Arc::clone(pool);
    vm.register(
        "__std_io_write_text_async",
        move |vm: &mut Vm, args: &[Value]| {
            let path = need_str(vm, "io.write_text_async", &args[0])?;
            let text = need_str(vm, "io.write_text_async", &args[1])?;
            Ok(thread::spawn_blocking(vm, &p, move || {
                fs::write(&path, text.as_bytes())
                    .map(|()| Wire::None)
                    .map_err(|e| write_error("write_text", &path, &e))
            }))
        },
    );

    let p = Arc::clone(pool);
    vm.register(
        "__std_io_append_text_async",
        move |vm: &mut Vm, args: &[Value]| {
            let path = need_str(vm, "io.append_text_async", &args[0])?;
            let text = need_str(vm, "io.append_text_async", &args[1])?;
            Ok(thread::spawn_blocking(vm, &p, move || {
                use std::io::Write;
                match fs::OpenOptions::new().create(true).append(true).open(&path) {
                    Ok(mut f) => f
                        .write_all(text.as_bytes())
                        .map(|()| Wire::None)
                        .map_err(|e| write_error("append_text", &path, &e)),
                    Err(e) => Err(write_error("append_text", &path, &e)),
                }
            }))
        },
    );

    // 存在性：从不抛错。
    let p = Arc::clone(pool);
    vm.register("__std_io_exists_async", move |vm: &mut Vm, args: &[Value]| {
        let path = need_str(vm, "io.exists_async", &args[0])?;
        Ok(thread::spawn_blocking(vm, &p, move || {
            Ok(Wire::Bool(std::path::Path::new(&path).exists()))
        }))
    });

    // 列目录：出错给空数组。
    let p = Arc::clone(pool);
    vm.register(
        "__std_io_list_dir_async",
        move |vm: &mut Vm, args: &[Value]| {
            let path = need_str(vm, "io.list_dir_async", &args[0])?;
            Ok(thread::spawn_blocking(vm, &p, move || {
                let mut items: Vec<Wire> = Vec::new();
                if let Ok(rd) = fs::read_dir(&path) {
                    for e in rd.flatten() {
                        let name = e.file_name().to_string_lossy().to_string();
                        items.push(Wire::Str(name));
                    }
                }
                items.sort_by_key(|w| match w {
                    Wire::Str(s) => s.clone(),
                    _ => String::new(),
                });
                Ok(Wire::Array(items))
            }))
        },
    );

    // 删除 / 改名 / 建目录的异步版（ADR-081）：和同步版同一条语义，
    // 只是跑在池线程上。失败让 `await` 抛"任务失败：…"。
    let p = Arc::clone(pool);
    vm.register("__std_io_remove_async", move |vm: &mut Vm, args: &[Value]| {
        let path = need_str(vm, "io.remove_async", &args[0])?;
        Ok(thread::spawn_blocking(vm, &p, move || {
            let p = std::path::Path::new(&path);
            if !p.exists() {
                return Err(format!("`io.remove` failed: {path}: not found"));
            }
            if p.is_dir() {
                fs::remove_dir(p).map_err(|e| write_error("remove", &path, &e))?;
            } else {
                fs::remove_file(p).map_err(|e| write_error("remove", &path, &e))?;
            }
            Ok(Wire::None)
        }))
    });

    let p = Arc::clone(pool);
    vm.register("__std_io_rename_async", move |vm: &mut Vm, args: &[Value]| {
        let from = need_str(vm, "io.rename_async", &args[0])?;
        let to = need_str(vm, "io.rename_async", &args[1])?;
        Ok(thread::spawn_blocking(vm, &p, move || {
            if let Some(msg) = rename_refuses_dir_target(&to) {
                return Err(msg);
            }
            fs::rename(&from, &to)
                .map(|()| Wire::None)
                .map_err(|e| format!("`io.rename` failed: {from} → {to}: {e}"))
        }))
    });

    let p = Arc::clone(pool);
    vm.register("__std_io_mkdir_async", move |vm: &mut Vm, args: &[Value]| {
        let path = need_str(vm, "io.mkdir_async", &args[0])?;
        Ok(thread::spawn_blocking(vm, &p, move || {
            fs::create_dir_all(&path)
                .map(|()| Wire::None)
                .map_err(|e| write_error("mkdir", &path, &e))
        }))
    });
}

/// 池线程上的错误只能给一句话（`RuaError` 带 `Span`，那是这边的坐标系）。
/// `rename` 的目标如果是**已存在的目录**，一律报错（ADR-084）。
///
/// 不判的话这条会随平台走：`rename(2)` 允许把目标**空目录**顶掉，
/// `MoveFileExW` 不允许。脚本不该因为换了系统就删掉一个目录。
/// 文件不检查 —— 三个平台都覆盖，那是想要的行为。
#[cfg(feature = "io")]
fn rename_refuses_dir_target(to: &str) -> Option<String> {
    if std::path::Path::new(to).is_dir() {
        Some(format!("`io.rename` failed: {to} is a directory, and directories are not overwritten"))
    } else {
        None
    }
}

#[cfg(feature = "io")]
fn write_error(op: &str, path: &str, e: &std::io::Error) -> String {
    format!("`io.{op}` failed: {path}: {e}")
}
#[cfg(feature = "io")]
fn io_err(op: &str, path: &str, e: &std::io::Error) -> RuaError {
    RuaError::new(
        ErrorKind::HostError,
        format!("`io.{op}` failed: {path}: {e}"),
        Span::empty(),
    )
}

#[cfg(feature = "io")]
// ---------------------------------------------------------------- std.io

/// 去掉开头的 UTF-8 BOM（`U+FEFF`）。
///
/// Windows 记事本、Excel 导出的 CSV、PowerShell 的 `-Encoding utf8` 都会写
/// BOM。BOM 是**编码标记**不是内容 —— 留着它，`starts_with("a")` 就是 false、
/// 第一行字段名带一个看不见的字符，而且只在 Windows 上出错（ADR-084）。
///
/// 只去**开头**一个：中间的 `U+FEFF` 是零宽不换行空格的正常用法，不该动。
#[cfg(feature = "io")]
fn strip_utf8_bom(s: &str) -> &str {
    s.strip_prefix('\u{feff}').unwrap_or(s)
}

/// `io` 的同步实现。
///
/// `#[cfg]` 不能少：这个函数调的 `io_err` / `rename_refuses_dir_target` /
/// `strip_utf8_bom` 都挂在 `io` feature 上，少了这一行就是"关掉 io 之后整个
/// `rua-std` 编不过" —— 而"关掉文件能力"正是这个 feature 存在的理由（ADR-037）。
/// 2026-12-08 发现：所有测试都开着 `io` 跑，所以这个组合从没被编译过。
#[cfg(feature = "io")]
fn install_io(vm: &mut Vm) {
    use std::fs;
    use std::io::{Read as _, Write};
    use std::path::Path;

    // stdin（ADR-083）：`rua run a.rua < in.txt` / `cat x | rua run a.rua`。
    // 一次读到底，失败抛错 —— 读 stdin 失败只有"管道断了/编码不是 UTF-8"
    // 这两种，都不是脚本能补救的分支。
    vm.register("__std_io_read_all", |vm: &mut Vm, _args: &[Value]| {
        let mut s = String::new();
        std::io::stdin()
            .read_to_string(&mut s)
            .map_err(|e| io_err("read_all", "<stdin>", &e))?;
        // 重定向进来的文件可能带 BOM（`rua run a.rua < in.txt`）
        let s = strip_utf8_bom(&s).to_string();
        Ok(vm.host_string(&s))
    });

    // 逐行读：EOF 给 `None`（`while let` 的天然写法），行尾的 `\r\n` 去掉。
    // 没有缓冲句柄也能用：`Stdin` 内部自带锁与缓冲，`read_line` 是它的常规用法。
    vm.register("__std_io_read_line", |vm: &mut Vm, _args: &[Value]| {
        let mut buf = String::new();
        match std::io::stdin().read_line(&mut buf) {
            Ok(0) => Ok(Value::None),
            Ok(_) => {
                let line = buf
                    .strip_suffix("\r\n")
                    .or_else(|| buf.strip_suffix('\n'))
                    .unwrap_or(&buf);
                // 第一行可能带 BOM（`rua run a.rua < in.txt`）
                let line = strip_utf8_bom(line).to_string();
                Ok(vm.host_string(&line))
            }
            Err(e) => Err(io_err("read_line", "<stdin>", &e)),
        }
    });

    // 读失败给 `None`：文件不存在是正常分支（"先读配置，没有就用默认值"）。
    vm.register("__std_io_read_text", |vm: &mut Vm, args: &[Value]| {
        let path = need_str(vm, "io.read_text", &args[0])?;
        Ok(match fs::read_to_string(&path) {
            // BOM 在这一层去掉（ADR-084）：脚本拿到的第一个字符就是内容
            Ok(s) => {
                let s = strip_utf8_bom(&s).to_string();
                vm.host_string(&s)
            }
            Err(_) => Value::None,
        })
    });

    // 写失败抛错：脚本补救不了权限/磁盘问题，静默 `false` 只会让数据悄悄丢。
    vm.register("__std_io_write_text", |vm: &mut Vm, args: &[Value]| {
        let path = need_str(vm, "io.write_text", &args[0])?;
        let text = need_str(vm, "io.write_text", &args[1])?;
        fs::write(&path, text.as_bytes()).map_err(|e| io_err("write_text", &path, &e))?;
        Ok(Value::None)
    });

    vm.register("__std_io_append_text", |vm: &mut Vm, args: &[Value]| {
        let path = need_str(vm, "io.append_text", &args[0])?;
        let text = need_str(vm, "io.append_text", &args[1])?;
        let mut f = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| io_err("append_text", &path, &e))?;
        f.write_all(text.as_bytes())
            .map_err(|e| io_err("append_text", &path, &e))?;
        Ok(Value::None)
    });

    vm.register("__std_io_exists", |vm: &mut Vm, args: &[Value]| {
        let path = need_str(vm, "io.exists", &args[0])?;
        Ok(Value::Bool(Path::new(&path).exists()))
    });

    // 列不出来就给空数组 —— "没有可列的东西"。要区分"不存在"和"空的"
    // 先调 `exists`。
    vm.register("__std_io_list_dir", |vm: &mut Vm, args: &[Value]| {
        let path = need_str(vm, "io.list_dir", &args[0])?;
        let mut names: Vec<String> = Vec::new();
        if let Ok(rd) = fs::read_dir(&path) {
            for entry in rd.flatten() {
                if let Some(n) = entry.file_name().to_str() {
                    names.push(n.to_string());
                }
            }
        }
        names.sort();
        let items: Vec<Value> = names.iter().map(|n| vm.host_string(n)).collect();
        Ok(vm.host_array(items))
    });

    // 删除（ADR-081）：文件或**空**目录。删不掉就抛错 —— 和写一样，
    // 脚本补救不了权限问题，静默 `false` 只会让调用点以为删好了。
    vm.register("__std_io_remove", |vm: &mut Vm, args: &[Value]| {
        let path = need_str(vm, "io.remove", &args[0])?;
        let p = Path::new(&path);
        if !p.exists() {
            return Err(RuaError::new(
                ErrorKind::HostError,
                format!("`io.remove` failed: {path}: not found"),
                Span::empty(),
            ));
        }
        if p.is_dir() {
            // 非空目录这里会报"目录不是空的" —— 不做递归删除，那种事该由
            // 调用方自己写清楚（一个一个删，或者先 `list_dir`）
            fs::remove_dir(p).map_err(|e| io_err("remove", &path, &e))?;
        } else {
            fs::remove_file(p).map_err(|e| io_err("remove", &path, &e))?;
        }
        Ok(Value::None)
    });

    // 改名 / 移动（ADR-084）。**文件**的目标存在就覆盖，三平台一致：
    // `fs::rename` 在 Unix 是 `rename(2)`、在 Windows 是
    // `MoveFileExW(MOVEFILE_REPLACE_EXISTING)`，两者都覆盖已存在的文件。
    // **目录**的目标存在就报错 —— 这里要先自己判一下：`rename(2)` 在目标是
    // 空目录时会成功地把目录顶掉，Windows 则失败。同一条脚本在两边结果不同，
    // 而"合并目录"本来就不该由 rename 顺手决定。
    vm.register("__std_io_rename", |vm: &mut Vm, args: &[Value]| {
        let from = need_str(vm, "io.rename", &args[0])?;
        let to = need_str(vm, "io.rename", &args[1])?;
        if let Some(msg) = rename_refuses_dir_target(&to) {
            return Err(RuaError::new(ErrorKind::HostError, msg, Span::empty()));
        }
        fs::rename(&from, &to).map_err(|e| {
            RuaError::new(
                ErrorKind::HostError,
                format!("`io.rename` failed: {from} → {to}: {e}"),
                Span::empty(),
            )
        })?;
        Ok(Value::None)
    });

    // 建目录：**递归**创建，已存在不算错（`mkdir -p` 的语义）。
    // 单层语义在脚本里没好处 —— 少一级父目录就失败，调用点还得自己补。
    vm.register("__std_io_mkdir", |vm: &mut Vm, args: &[Value]| {
        let path = need_str(vm, "io.mkdir", &args[0])?;
        let p = Path::new(&path);
        if p.is_dir() {
            return Ok(Value::None);
        }
        fs::create_dir_all(p).map_err(|e| io_err("mkdir", &path, &e))?;
        Ok(Value::None)
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use rua_core::MemoryLoader;

    /// 方法形式能编译，靠的是 `declare` 把签名填进 `builtin_methods`。
    /// 这张表空了不会报错 —— 只会让 `"a,b".split(",")` 静默退成 `any`。
    #[cfg(feature = "string")]
    #[test]
    fn declare_fills_builtin_methods() {
        let mut ext = ExternalSymbols::default();
        declare(&mut ext);
        let sig = ext
            .builtin_methods
            .get(&("string".to_string(), "split".to_string()))
            .expect("`string.split` should have a signature");
        assert_eq!(sig.params.len(), 1, "method calls list only explicit parameters, not the receiver");
        assert!(sig.ret.is_some(), "the return type must be declared, or every layer outside becomes any");
        // `join` 的接收者是数组
        assert!(
            ext.builtin_methods
                .contains_key(&("array".to_string(), "join".to_string())),
            "`array.join` must hang off arrays"
        );
    }

    fn loader() -> StdLoader {
        StdLoader::new(Box::new(MemoryLoader::new(vec![(
            "game.main".to_string(),
            "fn main() {}".to_string(),
        )])))
    }

    /// 没开 `io` 的构建里，`use std::io` 必须在**那一行**就报"未找到"，
    /// 而不是编译通过、调到 `io::read_text` 才说没有这个函数。
    /// 这条只在 `--no-default-features` 下跑（workspace 里 feature 会被合并）。
    #[cfg(not(feature = "io"))]
    #[test]
    fn io_is_absent_without_the_feature() {
        let inner = MemoryLoader::new(vec![(
            "main".to_string(),
            "use std::io;\nfn main() {}\n".to_string(),
        )]);
        let l = StdLoader::new(Box::new(inner));
        let g =
            rua_analysis::load_module_graph_with("main", &l, &ExternalSymbols::default());
        let msgs: Vec<String> = g
            .modules
            .iter()
            .flat_map(|m| m.diagnostics.iter().map(|d| d.message.clone()))
            .collect();
        assert!(
            msgs.iter()
                .any(|m| m.contains("std.io") && m.contains("was not found")),
            "actual diagnostics: {msgs:?}"
        );
    }

    #[test]
    fn std_modules_come_from_the_binary() {
        let l = loader();
        let m = l.load("std.result").expect("the standard library ships embedded sources");
        assert_eq!(m.path, "std.result");
        assert!(m.text.contains("enum Result"));
        assert!(l.exists("std.result"));
    }

    #[test]
    fn everything_else_falls_through() {
        let l = loader();
        assert!(l.exists("game.main"));
        assert!(matches!(l.load("nope"), Err(LoaderError::NotFound)));
    }

    #[test]
    fn enabled_modules_are_listed() {
        let names: Vec<_> = StdLoader::modules().collect();
        assert!(names.contains(&"std.result"));
        assert!(names.contains(&"std.math"));
        #[cfg(not(feature = "std-time"))]
        assert!(!names.contains(&"std.time"), "std.time should not exist without the std-time feature");
    }

    #[test]
    fn every_host_decl_has_a_home() {
        // 声明了宿主函数却没人包装，等于白注册一份实现。
        // 两种合法归宿：直接编成内建方法（`core_method_of` / `string_method_of`），
        // 或者被某个编进来的 `std` 模块的 `.rua` 源码调用。
        //
        // 以前这里按名字猜"含 math 就是 std.math，否则 std.time"，`int.abs`
        // 这类内建方法和 `std.io` / `std.path` 全被猜成 `std.time`，于是
        // `--no-default-features` 下必挂、全 feature 下靠歪打正着才过。
        for h in hosts() {
            #[cfg(feature = "string")]
            let is_method = core_method_of(h.name).is_some() || string_method_of(h.name).is_some();
            #[cfg(not(feature = "string"))]
            let is_method = core_method_of(h.name).is_some();
            if is_method {
                continue;
            }
            let home = SOURCES.iter().find(|m| m.body.contains(h.name));
            assert!(
                home.is_some(),
                "`{}` has no method form, and no compiled-in `std` module wraps it",
                h.name
            );
        }
    }

    #[test]
    fn revision_tracks_content() {
        let a = Revision::of("1");
        let b = Revision::of("2");
        assert_ne!(a, b);
        assert_eq!(a, Revision::of("1"));
    }
}

