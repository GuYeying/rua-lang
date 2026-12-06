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
//! 3. **`buffer(n)`**：脚本侧的低频分配，`Kind::Bytes`，由 GC 管（ADR-071）。
//!
//! 静态侧只到"调用点的实参个数/类型被查"（ADR-069）；签名对不对是运行期的事，
//! 抄错了就是 UB —— 用户已明确接受这个代价。

use std::rc::Rc;
use std::sync::{Mutex, OnceLock};

use rua_vm::layout;
use rua_vm::native::{self, Sig};
use rua_vm::{HostFn, Vm};

use crate::{need_int, need_str, HostDecl};
use rua_core::{ErrorKind, LayoutRef, RuaError, Span, Value};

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
    // 字节缓冲（ADR-071）。方法那几条的 `params[0]` 是接收者 `bytes`，
    // 与非方法形式的签名同一个形状（VM 调方法时把接收者塞进 `args[0]`）。
    HostDecl {
        name: "__std_ctypes_buffer",
        params: &["int"],
        ret: Some("bytes"),
    },
    HostDecl {
        name: "__std_bytes_len",
        params: &["bytes"],
        ret: Some("int"),
    },
    HostDecl {
        name: "__std_bytes_read",
        params: &["bytes", "int", "int"],
        ret: Some("string"),
    },
    HostDecl {
        name: "__std_bytes_write",
        params: &["bytes", "int", "string"],
        ret: Some("int"),
    },
    HostDecl {
        name: "__std_bytes_get",
        params: &["bytes", "int"],
        ret: Some("int"),
    },
    HostDecl {
        name: "__std_bytes_set",
        params: &["bytes", "int", "int"],
        ret: Some("None"),
    },
    // `b.at(off)`：缓冲里第 off 字节的地址。包装 C 的"取字段地址"
    // （`strcpy(s.at(S.offset("tag")), "hi")`）必需 —— 只给整块缓冲的指针，
    // 没法传 `&s->field`。
    HostDecl {
        name: "__std_bytes_at",
        params: &["bytes", "int"],
        ret: Some("c_ptr"),
    },
    // 结构体布局（ADR-072）。`get` 的返回可能是 int / float / string，
    // 所以静态上是 `any` —— 与 `symbol` 同一条口径（运行期才知道形状）。
    HostDecl {
        name: "__std_ctypes_layout",
        params: &["string", "array"],
        ret: Some("layout"),
    },
    HostDecl {
        name: "__std_layout_size",
        params: &["layout"],
        ret: Some("int"),
    },
    HostDecl {
        name: "__std_layout_align",
        params: &["layout"],
        ret: Some("int"),
    },
    HostDecl {
        name: "__std_layout_offset",
        params: &["layout", "string"],
        ret: Some("int"),
    },
    HostDecl {
        name: "__std_layout_fields",
        params: &["layout"],
        ret: Some("array"),
    },
    HostDecl {
        name: "__std_layout_new",
        params: &["layout"],
        ret: Some("bytes"),
    },
    HostDecl {
        name: "__std_layout_get",
        params: &["layout", "bytes", "string"],
        ret: Some("any"),
    },
    HostDecl {
        name: "__std_layout_set",
        params: &["layout", "bytes", "string", "any"],
        ret: Some("None"),
    },
];

/// `__std_bytes_read` → `("bytes", "read")`。
///
/// 与 `CORE_HOSTS` 的 `core_method_of` 同一套机制：一份实现两个入口
/// （宿主函数名 + `bytes` 上的方法名）。
pub(crate) fn method_of(host: &str) -> Option<(&'static str, &'static str)> {
    Some(match host {
        "__std_bytes_len" => ("bytes", "len"),
        "__std_bytes_read" => ("bytes", "read"),
        "__std_bytes_write" => ("bytes", "write"),
        "__std_bytes_get" => ("bytes", "get"),
        "__std_bytes_set" => ("bytes", "set"),
        "__std_bytes_at" => ("bytes", "at"),
        "__std_layout_size" => ("layout", "size"),
        "__std_layout_align" => ("layout", "align"),
        "__std_layout_offset" => ("layout", "offset"),
        "__std_layout_fields" => ("layout", "fields"),
        "__std_layout_new" => ("layout", "new"),
        "__std_layout_get" => ("layout", "get"),
        "__std_layout_set" => ("layout", "set"),
        _ => return None,
    })
}

/// 一次 `buffer(n)` 的上限。和 `string.repeat` 的 `REPEAT_LIMIT` 同一个理由：
/// `buffer(1 << 40)` 会先把进程吃掉再报错。64 MiB 够装下要交给 C 的任何
/// 单块结构（真要更大就分块，那本来也是 C 侧的常规做法）。
const BUFFER_LIMIT: usize = 16 * 1024 * 1024;

pub(crate) fn install(vm: &mut Vm) {
    /// 一份实现挂两个入口：宿主函数名（`bytes::read(b, ...)`）与类型方法
    /// （`b.read(...)`）。arity 从 `CTYPES_HOSTS` 数出来，不手写。
    fn both(vm: &mut Vm, host: &'static str, method: &'static str, f: HostFn) {
        let (ty, name) = method_of(host).expect("每条方法都该在 method_of 里");
        debug_assert_eq!(name, method, "`{host}` 的方法名两张表不一致");
        let arity = CTYPES_HOSTS
            .iter()
            .find(|h| h.name == host)
            .map(|h| h.params.len().saturating_sub(1))
            .unwrap_or(0);
        vm.register_rc(host, f.clone());
        vm.register_type_method(ty, name, arity, f);
    }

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

    // ---- 字节缓冲（ADR-071）----
    //
    // 一块由 GC 管的内存：脚本只通过下面这几个方法碰它，**永远拿不到裸指针**。
    // 只有作为 `c_ptr` / `c_string` 实参时才在封送里短暂取一次地址
    // （`Vm::call_cfunc` 直接认 `Value::Bytes`）。

    vm.register("__std_ctypes_buffer", |vm: &mut Vm, args: &[Value]| {
        let n = need_int("ctypes.buffer", &args[0])?;
        if n < 0 {
            return Err(bad(format!("`ctypes.buffer` 的长度不能是负数（{n}）")));
        }
        let n = n as usize;
        if n > BUFFER_LIMIT {
            return Err(bad(format!(
                "`ctypes.buffer` 一次最多 {BUFFER_LIMIT} 字节（要 {n}）：更大的块在 C 侧分块更合适"
            )));
        }
        // 内容全 0：C 那边最常见的期待是"写完一段字符串，后面自然有终止符"。
        Ok(vm.host_bytes(vec![0u8; n]))
    });

    fn recv_len(vm: &Vm, name: &str, v: &Value) -> Result<usize, RuaError> {
        vm.host_bytes_len(v).ok_or_else(|| {
            bad(format!("`bytes.{name}` 的接收者不是 `bytes`（类型检查该在编译期拦住）"))
        })
    }

    /// 越界一律报错，**不截断**：只读写进去半截是最难查的一类错。
    fn range(name: &str, off: i64, n: i64, len: usize) -> Result<(usize, usize), RuaError> {
        if off < 0 || n < 0 {
            return Err(bad(format!(
                "`bytes.{name}` 的偏移/长度不能是负数（{off}, {n}）"
            )));
        }
        let (off, n) = (off as usize, n as usize);
        match off.checked_add(n) {
            Some(end) if end <= len => Ok((off, n)),
            _ => Err(bad(format!(
                "`bytes.{name}` 越界：[{off}, {off}+{n}) 超出长度 {len}"
            ))),
        }
    }

    both(vm, "__std_bytes_len", "len", Rc::new(|vm: &mut Vm, args: &[Value]| {
        let len = recv_len(vm, "len", &args[0])?;
        Ok(Value::Int(len as i64))
    }));

    both(vm, "__std_bytes_read", "read", Rc::new(|vm: &mut Vm, args: &[Value]| {
        let len = recv_len(vm, "read", &args[0])?;
        let off = need_int("bytes.read", &args[1])?;
        let n = need_int("bytes.read", &args[2])?;
        let (off, n) = range("read", off, n, len)?;
        let text = {
            let s = vm
                .host_bytes_slice(&args[0], off, n)
                .ok_or_else(|| bad("`bytes.read` 的缓冲引用已失效".to_string()))?;
            // 到第一个 NUL 为止：C 写进来的是 NUL 结尾的文本，后面那截
            // 是缓冲里上一轮的残留，读出来只会误导人。
            let cut = s.iter().position(|b| *b == 0).unwrap_or(s.len());
            // 非 UTF-8 用替换字符，不报错：这块内存是 C 写的，脚本管不了
            // 它写了什么；要逐字节看有 `get`。
            String::from_utf8_lossy(&s[..cut]).into_owned()
        };
        Ok(vm.host_string(&text))
    }));

    both(vm, "__std_bytes_write", "write", Rc::new(|vm: &mut Vm, args: &[Value]| {
        let len = recv_len(vm, "write", &args[0])?;
        let off = need_int("bytes.write", &args[1])?;
        let s = need_str(vm, "bytes.write", &args[2])?;
        let (off, _) = range("write", off, s.len() as i64, len)?;
        vm.host_bytes_put(&args[0], off, s.as_bytes())
            .ok_or_else(|| bad("`bytes.write` 的缓冲引用已失效".to_string()))?;
        Ok(Value::Int(s.len() as i64))
    }));

    both(vm, "__std_bytes_get", "get", Rc::new(|vm: &mut Vm, args: &[Value]| {
        let len = recv_len(vm, "get", &args[0])?;
        let off = need_int("bytes.get", &args[1])?;
        let (off, _) = range("get", off, 1, len)?;
        let b = vm
            .host_bytes_at(&args[0], off)
            .ok_or_else(|| bad("`bytes.get` 的缓冲引用已失效".to_string()))?;
        Ok(Value::Int(b as i64))
    }));

    both(vm, "__std_bytes_set", "set", Rc::new(|vm: &mut Vm, args: &[Value]| {
        let len = recv_len(vm, "set", &args[0])?;
        let off = need_int("bytes.set", &args[1])?;
        let v = need_int("bytes.set", &args[2])?;
        if !(0..=255).contains(&v) {
            return Err(bad(format!("`bytes.set` 只写一个字节：{v} 不在 0..=255")));
        }
        let (off, _) = range("set", off, 1, len)?;
        vm.host_bytes_set(&args[0], off, v as u8)
            .ok_or_else(|| bad("`bytes.set` 的缓冲引用已失效".to_string()))?;
        Ok(Value::None)
    }));

    // `b.at(off)`：第 off 字节的**指针**（ADR-074）。`off == len` 允许（C 侧当
    // 尾部哨兵），再往后就是"缓冲外面"，直接报 —— 边界留在这儿，脚本不用自己算。
    both(vm, "__std_bytes_at", "at", Rc::new(|vm: &mut Vm, args: &[Value]| {
        let len = recv_len(vm, "at", &args[0])?;
        let off = need_int("bytes.at", &args[1])?;
        if off < 0 || off as usize > len {
            return Err(bad(format!(
                "`bytes.at` 越界：偏移 {off} 超出 [0, {len}]"
            )));
        }
        // 返回 `(缓冲, 偏移)` 而不是地址：地址在封送那一刻才算，脚本侧永远拿不到
        // 一个可以丢来丢去的整数。这样指针自己就是一条 GC 根。
        match &args[0] {
            Value::Bytes(r) => Ok(Value::CPtr(rua_core::CPtrRef::new(*r, off as u32))),
            _ => Err(bad("`bytes.at` 的接收者不是缓冲".to_string())),
        }
    }));

    // ---- 结构体布局（ADR-072）----
    //
    // 布局是**表**，不是类型：字段名、偏移、宽度都在进程级的只读表里
    // （`rua_vm::layout`），`Value::Layout` 只放表下标。字段名写错、类型装不下、
    // 缓冲太小，都只能在运行期报 —— 与 `symbol` 的签名字符串同一条口径。

    fn lay_id(v: &Value, who: &str) -> Result<u32, RuaError> {
        match v {
            Value::Layout(r) => Ok(r.0),
            _ => Err(bad(format!("`{who}` 的接收者不是 `layout`"))),
        }
    }

    vm.register("__std_ctypes_layout", |vm: &mut Vm, args: &[Value]| {
        let name = need_str(vm, "ctypes.layout", &args[0])?;
        let items = vm.host_array_get(&args[1]).ok_or_else(|| {
            bad("`ctypes.layout` 第二个参数要数组：`[\"x:i32\", \"y:i32\"]`".to_string())
        })?;
        let mut specs = Vec::with_capacity(items.len());
        for (i, it) in items.iter().enumerate() {
            let s = vm
                .host_text(it)
                .ok_or_else(|| bad(format!("`ctypes.layout` 第 {i} 个字段不是字符串")))?;
            specs.push(s.to_string());
        }
        let id = layout::intern(&name, &specs).map_err(bad)?;
        Ok(Value::Layout(LayoutRef(id)))
    });

    both(vm, "__std_layout_size", "size", Rc::new(|_vm: &mut Vm, args: &[Value]| {
        let id = lay_id(&args[0], "layout.size")?;
        let n = layout::with(|t| t.get(id as usize).map(|l| l.size))
            .ok_or_else(|| bad("布局登记号已失效".to_string()))?;
        Ok(Value::Int(n as i64))
    }));

    both(vm, "__std_layout_align", "align", Rc::new(|_vm: &mut Vm, args: &[Value]| {
        let id = lay_id(&args[0], "layout.align")?;
        let n = layout::with(|t| t.get(id as usize).map(|l| l.align))
            .ok_or_else(|| bad("布局登记号已失效".to_string()))?;
        Ok(Value::Int(n as i64))
    }));

    both(vm, "__std_layout_offset", "offset", Rc::new(|vm: &mut Vm, args: &[Value]| {
        let id = lay_id(&args[0], "layout.offset")?;
        let path = need_str(vm, "layout.offset", &args[1])?;
        // 传 `usize::MAX` 当"缓冲无限长"：这里只想问偏移，不该因为没给缓冲而报越界。
        let off = layout::with(|t| layout::resolve(t, id, &path, usize::MAX).map(|(o, _)| o))
            .map_err(bad)?;
        Ok(Value::Int(off as i64))
    }));

    both(vm, "__std_layout_fields", "fields", Rc::new(|vm: &mut Vm, args: &[Value]| {
        let id = lay_id(&args[0], "layout.fields")?;
        let names: Vec<String> = layout::with(|t| {
            t.get(id as usize)
                .map(|l| l.fields.iter().map(|f| f.name.clone()).collect())
                .unwrap_or_default()
        });
        let items: Vec<Value> = names.iter().map(|n| vm.host_string(n)).collect();
        Ok(vm.host_array(items))
    }));

    both(vm, "__std_layout_new", "new", Rc::new(|vm: &mut Vm, args: &[Value]| {
        let id = lay_id(&args[0], "layout.new")?;
        let n = layout::with(|t| t.get(id as usize).map(|l| l.size))
            .ok_or_else(|| bad("布局登记号已失效".to_string()))?;
        Ok(vm.host_bytes(vec![0u8; n]))
    }));

    both(vm, "__std_layout_get", "get", Rc::new(|vm: &mut Vm, args: &[Value]| {
        let id = lay_id(&args[0], "layout.get")?;
        let len = vm
            .host_bytes_len(&args[1])
            .ok_or_else(|| bad("`layout.get` 第二个参数要 `bytes`（`layout.new()` 造的）".to_string()))?;
        let path = need_str(vm, "layout.get", &args[2])?;
        let got = {
            let buf = vm
                .host_bytes_slice(&args[1], 0, len)
                .ok_or_else(|| bad("缓冲引用已失效".to_string()))?;
            layout::with(|t| layout::read(t, id, buf, &path)).map_err(bad)?
        };
        Ok(match got {
            layout::Read::Int(i) => Value::Int(i),
            layout::Read::Float(f) => Value::Float(f),
            layout::Read::Text(s) => vm.host_string(&s),
        })
    }));

    both(vm, "__std_layout_set", "set", Rc::new(|vm: &mut Vm, args: &[Value]| {
        let id = lay_id(&args[0], "layout.set")?;
        let path = need_str(vm, "layout.set", &args[2])?;
        // 先问清楚目标是哪一段：`c[N]` 要写文本，其余走 `layout::write`。
        let (off, n, is_text, is_ptr) = layout::with(|t| {
            layout::resolve(t, id, &path, usize::MAX).map(|(off, ty)| {
                let n = layout::size_of(t, ty).unwrap_or(0);
                let is_text = matches!(ty, layout::LTy::Arr(inner, _) if matches!(**inner, layout::LTy::U8));
                let is_ptr = matches!(ty, layout::LTy::Ptr);
                (off, n, is_text, is_ptr)
            })
        })
        .map_err(bad)?;
        if is_text {
            let s = need_str(vm, "layout.set", &args[3])?;
            if s.len() > n {
                return Err(bad(format!(
                    "字段 `{path}` 是 `c[{n}]`，文本 {} 字节太长（超出部分没有地方放，也不会自动截断）",
                    s.len()
                )));
            }
            let mut bytes = vec![0u8; n];
            bytes[..s.len()].copy_from_slice(s.as_bytes());
            vm.host_bytes_put(&args[1], off, &bytes)
                .ok_or_else(|| bad("缓冲引用已失效".to_string()))?;
        } else {
            // 指针字段收 `c_ptr`（ADR-075）：arena 只有 `Vm` 看得见，布局表看不见，
            // 所以先把（缓冲, 偏移）算成地址，再按整数写进去。链表节点、回调表、
            // 指针数组都靠这一条。
            let v = match &args[3] {
                Value::CPtr(p) if is_ptr => Value::Int(
                    vm.cptr_addr(*p)
                        .ok_or_else(|| bad(format!("字段 `{path}` 的指针越界或缓冲已失效")))?
                        as i64,
                ),
                // 外部地址（ADR-076）：它本来就是地址，直接写。
                Value::ExtPtr(a) if is_ptr => Value::Int(*a as i64),
                other => other.clone(),
            };
            let buf = vm
                .host_bytes_mut(&args[1])
                .ok_or_else(|| bad("`layout.set` 第二个参数要 `bytes`".to_string()))?;
            layout::with(|t| layout::write(t, id, buf, &path, &v)).map_err(bad)?;
        }
        Ok(Value::None)
    }));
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