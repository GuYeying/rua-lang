//! 外部函数指针：登记表 + 调用（ADR-069 / ADR-070）。
//!
//! 三件事要分清：
//!
//! 1. **值**只带一个登记号（`CFuncRef`），不带地址 —— 地址不进脚本可见的地方。
//! 2. **表**是进程级的，一次登记永不撤销：`dlclose` / `FreeLibrary` 会让已经
//!    发出去的指针悬空，热重载那套东西不在这一版里（`ctypes-model.md` 的
//!    "明确不做"第 3 条）。
//! 3. **调用**按签名把实参摊成整数/指针塞给目标。v1 只支持整数与指针，
//!    浮点参数要 XMM 寄存器，得为每个位置单独生成一条调用路径 —— 不在这一版。

use std::sync::{Mutex, OnceLock};

use rua_core::CFuncRef;

/// C 侧的标量种类。宽度在这里定死，`c_int` 就是 32 位，不看平台。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CType {
    /// `int` / `int32_t`。
    I32,
    /// `unsigned int`。
    U32,
    I64,
    U64,
    /// 指针：`void*`、`char*` 的地址面（脚本侧只能用 `int` 递进来）。
    Ptr,
    /// `const char*`：脚本给 `string`，这里临时摊成 NUL 结尾的缓冲。
    CStr,
    /// 不返回值。
    Void,
    /// 浮点：解析得出来，调用点明确拒绝（见模块注释第 3 条）。
    Float,
}

impl CType {
    /// 一个类型名怎么读。名字与 `c_int` 那族对齐（ADR-069 §3）。
    pub fn parse(s: &str) -> Option<CType> {
        Some(match s.trim() {
            "void" => CType::Void,
            "i8" | "u8" | "i16" | "u16" | "i32" | "int" | "c_int" | "c_char" => CType::I32,
            "u32" | "c_uint" => CType::U32,
            "i64" | "long" | "c_long" | "isize" => CType::I64,
            "u64" | "size_t" | "c_size_t" | "c_ulong" | "usize" => CType::U64,
            "ptr" | "c_ptr" => CType::Ptr,
            "cstring" | "c_string" | "str" => CType::CStr,
            "f32" | "f64" | "float" | "c_float" | "c_double" => CType::Float,
            _ => return None,
        })
    }
}

/// 一个外部函数的签名：`i32(i32, cstring)` = 参数 `(i32, cstring)`、返回 `i32`。
#[derive(Clone, Debug)]
pub struct Sig {
    pub params: Vec<CType>,
    pub ret: CType,
}

impl Sig {
    /// `"i32(i32,cstring)"` / `"void()"`。**一个来源**：脚本里 `ctypes::symbol`
    /// 的第三个实参。写错了在这里就报，不带病登记。
    pub fn parse(s: &str) -> Result<Sig, String> {
        let s = s.trim();
        let open = s
            .find('(')
            .ok_or_else(|| format!("签名 `{s}` 少了参数表：要写成 `返回(参数, ...)`"))?;
        let close = s
            .rfind(')')
            .filter(|c| *c > open)
            .ok_or_else(|| format!("签名 `{s}` 括号不配对"))?;
        let ret = CType::parse(&s[..open])
            .ok_or_else(|| format!("签名 `{s}` 里的返回类型 `{}` 不认识", &s[..open].trim()))?;
        let mut params = Vec::new();
        let inner = &s[open + 1..close];
        if !inner.trim().is_empty() {
            for p in inner.split(',') {
                params.push(
                    CType::parse(p)
                        .ok_or_else(|| format!("签名 `{s}` 里的参数类型 `{}` 不认识", p.trim()))?,
                );
            }
        }
        if !s[close + 1..].trim().is_empty() {
            return Err(format!("签名 `{s}` 在 `)` 之后还有内容"));
        }
        Ok(Sig { params, ret })
    }
}

struct Sym {
    addr: usize,
    sig: Sig,
}

fn table() -> &'static Mutex<Vec<Sym>> {
    static TABLE: OnceLock<Mutex<Vec<Sym>>> = OnceLock::new();
    TABLE.get_or_init(|| Mutex::new(Vec::new()))
}

/// 登记一个地址 + 签名，拿到脚本侧的值。
///
/// 同一个地址 + 同一份签名重复登记会复用旧号：`ctypes::symbol` 常写在循环里，
/// 每轮都塞一条表项没有意义，还会一直涨。
pub fn intern(addr: usize, sig: Sig) -> CFuncRef {
    let mut t = table().lock().unwrap_or_else(|p| p.into_inner());
    if let Some(i) = t.iter().position(|s| s.addr == addr && same_sig(&s.sig, &sig)) {
        return CFuncRef(i as u32);
    }
    t.push(Sym { addr, sig });
    CFuncRef((t.len() - 1) as u32)
}

fn same_sig(a: &Sig, b: &Sig) -> bool {
    a.ret == b.ret && a.params == b.params
}

/// 登记号 → 签名（拷贝一份，调用期间不持锁）。
pub fn sig_of(r: CFuncRef) -> Option<Sig> {
    let t = table().lock().unwrap_or_else(|p| p.into_inner());
    t.get(r.0 as usize).map(|s| s.sig.clone())
}

/// 真正跳进机器码。
///
/// **为什么一条 `extern "C" fn(u64, u64, u64, u64)` 够用**：x64 的整数/指针参数
/// 全走整数寄存器（Win64 是 RCX/RDX/R8/R9，SysV 是 RDI/RSI/RDX/RCX/R8/R9），
/// 前四个整数的摆放与参数个数无关；一个函数只要少收几个，多传的寄存器被忽略。
/// 所以 arity ≤ 4 的纯整数调用共用这一条桩。浮点参数走 XMM，混排要按位置换桩，
/// 见模块注释第 3 条。
///
/// # Safety
///
/// 调用方保证：`addr` 是个活着的函数，签名与实际 ABI 一致，参数类型对得上。
/// 签名抄错就是未定义行为 —— 这是 `ctypes` 的固有代价，用户已明确接受。
pub unsafe fn call_addr(addr: usize, args: &[u64]) -> u64 {
    debug_assert!(args.len() <= 4);
    let mut a = [0u64; 4];
    for (i, v) in args.iter().enumerate() {
        a[i] = *v;
    }
    let f: unsafe extern "C" fn(u64, u64, u64, u64) -> u64 = unsafe { std::mem::transmute(addr) };
    unsafe { f(a[0], a[1], a[2], a[3]) }
}

/// 登记号对应的地址。表项一旦有了就不会没有；查不到说明值来自别的进程
/// （比如 `Wire` 硬塞过来的），属于 bug。
pub fn addr_of(r: CFuncRef) -> Option<usize> {
    let t = table().lock().unwrap_or_else(|p| p.into_inner());
    t.get(r.0 as usize).map(|s| s.addr)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signature_string_parses() {
        let s = Sig::parse("i32(i32,cstring)").unwrap();
        assert_eq!(s.ret, CType::I32);
        assert_eq!(s.params, vec![CType::I32, CType::CStr]);

        let s = Sig::parse("void()").unwrap();
        assert_eq!(s.ret, CType::Void);
        assert!(s.params.is_empty());

        assert!(Sig::parse("i32").is_err(), "没有参数表要报");
        assert!(Sig::parse("i32(i32").is_err(), "括号不配对要报");
        assert!(Sig::parse("i32(i32) 多余").is_err(), "`)` 之后有东西要报");
        assert!(Sig::parse("wat(i32)").is_err(), "不认识的类型要报");
    }

    #[test]
    fn same_addr_and_sig_reuses_the_slot() {
        let a = intern(0x1000, Sig::parse("i32()").unwrap());
        let b = intern(0x1000, Sig::parse("i32()").unwrap());
        let c = intern(0x1000, Sig::parse("void()").unwrap());
        assert_eq!(a, b, "同址同签名该复用");
        assert_ne!(a, c, "同址不同签名是两条");
    }
}