//! `std.ctypes`：运行期加载动态库、按签名调外部函数（ADR-070）。
//!
//! 与已经存在的 `ffi` feature 分工：`ffi` 是**编译期静态绑定**（链接期就定死
//! 符号，由 Rust 宿主自己写 `extern "C"` 声明）；`ctypes` 是**运行期**——
//! 库名、符号名、签名都在脚本里，宿主事先不知道要调什么。
//!
//! 三块内存，边界写死（`ctypes-model.md` §3）：
//!
//! 1. **库句柄**：进程级，一次 `load` 永不释放。`FreeLibrary` / `dlclose` 会让
//!    已经发出去的函数指针悬空，热重载不在这一版。
//! 2. **封送缓冲**：调用级的临时 `CString`，调用返回即丢（见 `Vm::call_cfunc`）。
//! 3. **`buffer(n)`**：还没做，要等 `Kind::Bytes`（ADR-071）。
//!
//! 静态侧只到"调用点的实参个数/类型被查"（ADR-069）；签名对不对是运行期的事，
//! 抄错了就是 UB —— 用户已明确接受这个代价。

use std::sync::{Mutex, OnceLock};

use rua_vm::native::{self, Sig};
use rua_vm::Vm;

use crate::{need_int, need_str, HostDecl};
use rua_core::{ErrorKind, RuaError, Span, Value};

/// 脚本侧的函数名 → 声明。调用点检查用。
pub(crate) const CTYPES_HOSTS: &[HostDecl] = &[
    HostDecl {
        name: "__std_ctypes_load",
        params: &["string"],
        ret: Some("int?"),
    },
    // 返回 `any`：真正的静态类型由调用点那句 `c_function(...)` 注释给
    // （ADR-069 §5：两个来源，注释管检查、签名串管封送）。
    HostDecl {
        name: "__std_ctypes_symbol",
        params: &["int", "string", "string"],
        ret: Some("any"),
    },
];

pub(crate) fn install(vm: &mut Vm) {
    vm.register("__std_ctypes_load", |vm: &mut Vm, args: &[Value]| {
        let path = need_str(vm, "ctypes.load", &args[0])?;
        Ok(match sys::open(&path) {
            Some(h) => Value::Int(handle_for(h)),
            None => Value::None,
        })
    });

    vm.register("__std_ctypes_symbol", |vm: &mut Vm, args: &[Value]| {
        let lib = need_int("ctypes.symbol", &args[0])?;
        let name = need_str(vm, "ctypes.symbol", &args[1])?;
        let sig = need_str(vm, "ctypes.symbol", &args[2])?;
        let base = handle_at(lib).ok_or_else(|| {
            RuaError::new(
                ErrorKind::HostError,
                format!("`ctypes.symbol` 的库句柄 {lib} 不存在（句柄只来自 `ctypes.load`）"),
                Span::empty(),
            )
        })?;
        let sig = Sig::parse(&sig).map_err(|m| bad(m))?;
        let addr = sys::sym(base, &name).ok_or_else(|| {
            bad(format!("`{name}` 不在这张库里（名字要写导出名，不带修饰）"))
        })?;
        Ok(Value::CFunc(native::intern(addr, sig)))
    });
}

fn bad(m: String) -> RuaError {
    RuaError::new(ErrorKind::HostError, m, Span::empty())
}

// ---------------------------------------------------------------- 库句柄表

/// 进程级的库句柄表，下标 + 1 = 脚本手里的句柄号。
///
/// 0 留给"没有"：`load` 失败给 `None`，不该有一个看起来像句柄的 0。
fn libs() -> &'static Mutex<Vec<usize>> {
    static LIBS: OnceLock<Mutex<Vec<usize>>> = OnceLock::new();
    LIBS.get_or_init(|| Mutex::new(Vec::new()))
}

fn handle_for(h: usize) -> i64 {
    let mut t = libs().lock().unwrap_or_else(|p| p.into_inner());
    if let Some(i) = t.iter().position(|x| *x == h) {
        return (i + 1) as i64;
    }
    t.push(h);
    t.len() as i64
}

fn handle_at(id: i64) -> Option<usize> {
    if id <= 0 {
        return None;
    }
    let t = libs().lock().unwrap_or_else(|p| p.into_inner());
    t.get((id - 1) as usize).copied()
}

// ---------------------------------------------------------------- 平台绑定
//
// 不引外部 crate（`ctypes-model.md` 的落地清单最后一条）：就要四个符号，
// 手写 `extern` 声明比带一个 `libloading` 干净。

#[cfg(windows)]
mod sys {
    use std::ffi::CString;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryW(name: *const u16) -> *mut core::ffi::c_void;
        fn GetProcAddress(lib: *mut core::ffi::c_void, name: *const u8) -> *mut core::ffi::c_void;
    }

    /// `LoadLibraryW` 吃宽字符：路径按 UTF-16 摊开再补 NUL。
    pub fn open(path: &str) -> Option<usize> {
        let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
        let h = unsafe { LoadLibraryW(wide.as_ptr()) };
        if h.is_null() {
            None
        } else {
            Some(h as usize)
        }
    }

    /// `GetProcAddress` 要 ASCII 符号名 + NUL。名字里出现非 ASCII 直接当没找到
    /// —— 导出表里也不会有这种名字。
    pub fn sym(lib: usize, name: &str) -> Option<usize> {
        let n = CString::new(name).ok()?;
        let p = unsafe { GetProcAddress(lib as *mut core::ffi::c_void, n.as_ptr() as *const u8) };
        if p.is_null() {
            None
        } else {
            Some(p as usize)
        }
    }
}

#[cfg(not(windows))]
mod sys {
    use std::ffi::{c_char, c_int, c_void, CString};

    unsafe extern "C" {
        fn dlopen(path: *const c_char, flags: c_int) -> *mut c_void;
        fn dlsym(lib: *mut c_void, name: *const c_char) -> *mut c_void;
    }

    /// `RTLD_NOW`（2）：现在就把符号解析完，别拖到第一次调用才炸。
    /// 不加 `RTLD_GLOBAL`：这个库的符号不该污染别的库。
    const RTLD_NOW: c_int = 2;

    pub fn open(path: &str) -> Option<usize> {
        let p = CString::new(path).ok()?;
        let h = unsafe { dlopen(p.as_ptr(), RTLD_NOW) };
        if h.is_null() {
            None
        } else {
            Some(h as usize)
        }
    }

    pub fn sym(lib: usize, name: &str) -> Option<usize> {
        let n = CString::new(name).ok()?;
        let p = unsafe { dlsym(lib as *mut c_void, n.as_ptr()) };
        if p.is_null() {
            None
        } else {
            Some(p as usize)
        }
    }
}