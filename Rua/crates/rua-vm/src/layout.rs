//! C 结构体布局（ADR-072）：字段名 → 偏移，外加按布局读写一块缓冲。
//!
//! 为什么在运行期做，而不是语言里的 `cstruct`：C 的布局规则（对齐、padding、
//! 平台差异）是一张**表**，不是一套类型。表可以拿 C 自己的 `sizeof` 逐条对，
//! 类型系统做不到这件事；而"字段名写错只能在运行期发现"的成本，和
//! `ctypes::symbol` 的签名字符串是同一条（用户已明确接受）。
//!
//! 这一版认这些字段类型：
//!
//! | 写法 | 宽度 | 对齐 |
//! | --- | --- | --- |
//! | `i8` / `u8` / `c` | 1 | 1 |
//! | `i16` / `u16` | 2 | 2 |
//! | `i32` / `u32` / `f32` | 4 | 4 |
//! | `i64` / `u64` / `f64` / `ptr` | 8 | 8 |
//! | `T[N]` | `size(T) × N` | `align(T)` |
//! | 另一个布局的名字 | 它的 size | 它的 align |
//!
//! 端序一律**本机**：这套东西存在的唯一理由是跟本机的 C 对齐，写死小端
//! 反而不对。

use std::sync::{Mutex, OnceLock};

use rua_core::Value;

/// 字段类型。
#[derive(Clone, Debug, PartialEq)]
pub enum LTy {
    I8,
    U8,
    I16,
    U16,
    I32,
    U32,
    I64,
    U64,
    Ptr,
    F32,
    F64,
    /// `T[N]`。
    Arr(Box<LTy>, usize),
    /// 另一个布局（表下标）。宽度在解析时已经从那张表里取到，存在 `Field` 上。
    Nested(u32),
}

impl LTy {
    /// 标量的宽度／对齐；数组与嵌套要查表，走 [`size_of`] / [`align_of`]。
    fn scalar_width(&self) -> Option<usize> {
        Some(match self {
            LTy::I8 | LTy::U8 => 1,
            LTy::I16 | LTy::U16 => 2,
            LTy::I32 | LTy::U32 | LTy::F32 => 4,
            LTy::I64 | LTy::U64 | LTy::Ptr | LTy::F64 => 8,
            _ => return None,
        })
    }
}

pub struct Field {
    pub name: String,
    pub ty: LTy,
    pub offset: usize,
    /// 已经展开的宽度（数组是总量，嵌套是那张表的 size）。
    pub size: usize,
    pub align: usize,
}

pub struct Layout {
    pub name: String,
    pub fields: Vec<Field>,
    pub size: usize,
    pub align: usize,
}

/// 一次 `buffer(n)` 的上限，与 `rua-std` 的 `BUFFER_LIMIT` 同一个数。
/// 这里再挡一次是为了 `i32[1_000_000_000]` 这种写法：布局算出来一个天文数字
/// 之后，`layout.new()` 才会 OOM，报错位置离现场太远。
const SIZE_LIMIT: usize = 64 * 1024 * 1024;

fn table() -> &'static Mutex<Vec<Layout>> {
    static TABLE: OnceLock<Mutex<Vec<Layout>>> = OnceLock::new();
    TABLE.get_or_init(|| Mutex::new(Vec::new()))
}

/// 在读锁保护下访问整张表。布局表只增不改，所以外面拿到的引用在闭包内有效。
pub fn with<R>(f: impl FnOnce(&[Layout]) -> R) -> R {
    let t = table().lock().unwrap_or_else(|p| p.into_inner());
    f(&t)
}

pub fn size_of(t: &[Layout], ty: &LTy) -> Option<usize> {
    Some(match ty {
        LTy::Arr(inner, n) => size_of(t, inner)? * n,
        LTy::Nested(id) => t.get(*id as usize)?.size,
        other => other.scalar_width()?,
    })
}

pub fn align_of(t: &[Layout], ty: &LTy) -> Option<usize> {
    Some(match ty {
        LTy::Arr(inner, _) => align_of(t, inner)?,
        LTy::Nested(id) => t.get(*id as usize)?.align,
        other => other.scalar_width()?,
    })
}

fn round_up(n: usize, align: usize) -> usize {
    (n + align - 1) / align * align
}

/// 登记（或复用）一个布局。
///
/// `specs` 是 `"名字:类型"` 的列表，顺序就是内存顺序。同名同形状重复登记
/// 返回同一个号（脚本里两个模块各写一遍 `Point` 是常事）；同名不同形状报错 ——
/// 静默换成后一份会让先前登记过的嵌套字段指向错误的内存。
pub fn intern(name: &str, specs: &[String]) -> Result<u32, String> {
    let mut t = table().lock().unwrap_or_else(|p| p.into_inner());
    let built = build(&t, name, specs)?;
    if let Some(i) = t.iter().position(|l| l.name == name) {
        let old = &t[i];
        let same = old.size == built.size
            && old.align == built.align
            && old.fields.len() == built.fields.len()
            && old.fields.iter().zip(&built.fields).all(|(a, b)| {
                a.name == b.name && a.offset == b.offset && a.ty == b.ty
            });
        if !same {
            return Err(format!(
                "布局 `{name}` 已经定义过，形状不同（旧 {} 字节，新 {} 字节）：同名不同形状会让先前登记的嵌套字段指向错的内存",
                old.size, built.size
            ));
        }
        return Ok(i as u32);
    }
    t.push(built);
    Ok((t.len() - 1) as u32)
}

fn build(t: &[Layout], name: &str, specs: &[String]) -> Result<Layout, String> {
    if name.is_empty() {
        return Err("布局名不能是空字符串".to_string());
    }
    if specs.is_empty() {
        return Err(format!("布局 `{name}` 没有字段"));
    }
    let mut fields: Vec<Field> = Vec::with_capacity(specs.len());
    let mut offset = 0usize;
    let mut max_align = 1usize;
    for spec in specs {
        let (fname, tys) = spec
            .split_once(':')
            .ok_or_else(|| format!("字段 `{spec}` 缺少冒号，写法是 `名字:类型`"))?;
        let fname = fname.trim();
        if fname.is_empty() {
            return Err(format!("字段 `{spec}` 没有名字"));
        }
        if fields.iter().any(|f| f.name == fname) {
            return Err(format!("布局 `{name}` 里字段 `{fname}` 重复"));
        }
        let ty = parse_ty(t, tys.trim())?;
        let size = size_of(t, &ty).ok_or_else(|| format!("字段 `{fname}` 的类型算不出宽度"))?;
        let align = align_of(t, &ty).ok_or_else(|| format!("字段 `{fname}` 的类型算不出对齐"))?;
        if size == 0 {
            return Err(format!("字段 `{fname}` 的宽度是 0（`T[0]`）"));
        }
        offset = round_up(offset, align);
        fields.push(Field {
            name: fname.to_string(),
            ty,
            offset,
            size,
            align,
        });
        offset += size;
        if offset > SIZE_LIMIT {
            return Err(format!(
                "布局 `{name}` 超过 {SIZE_LIMIT} 字节（算到字段 `{fname}` 就已经 {offset}）"
            ));
        }
        max_align = max_align.max(align);
    }
    Ok(Layout {
        name: name.to_string(),
        size: round_up(offset, max_align),
        align: max_align,
        fields,
    })
}

fn parse_ty(t: &[Layout], s: &str) -> Result<LTy, String> {
    // 数组后缀：`T[N]`。从右边剥，`i32[2][3]` 先剥 `[3]` —— 与 C 反过来读
    // 一致（`int a[2][3]` 是 2 个 3 元素数组），这里先不管多维：只剥一层。
    if let Some(open) = s.find('[') {
        let inner_ty = &s[..open];
        let rest = &s[open..];
        let close = rest
            .find(']')
            .ok_or_else(|| format!("类型 `{s}` 的 `[` 没有配对的 `]`"))?;
        let n: usize = rest[1..close]
            .trim()
            .parse()
            .map_err(|_| format!("类型 `{s}` 的数组长度不是数字"))?;
        if !rest[close + 1..].trim().is_empty() {
            return Err(format!(
                "类型 `{s}` 里 `]` 后面还有东西：这一版只支持一维数组（多维用嵌套布局表达）"
            ));
        }
        if n == 0 {
            return Err(format!("类型 `{s}` 的数组长度是 0"));
        }
        let inner = parse_ty(t, inner_ty.trim())?;
        return Ok(LTy::Arr(Box::new(inner), n));
    }
    Ok(match s {
        "i8" => LTy::I8,
        "u8" | "c" | "char" | "c_char" => LTy::U8,
        "i16" => LTy::I16,
        "u16" => LTy::U16,
        "i32" | "int" | "c_int" => LTy::I32,
        "u32" | "c_uint" => LTy::U32,
        "i64" | "long" | "c_long" => LTy::I64,
        "u64" | "size_t" | "c_size_t" => LTy::U64,
        "ptr" | "c_ptr" => LTy::Ptr,
        "f32" | "float" => LTy::F32,
        "f64" | "double" => LTy::F64,
        other => {
            let id = t
                .iter()
                .position(|l| l.name == other)
                .ok_or_else(|| {
                    format!("类型 `{other}` 不认识（嵌套布局要先登记，再做外层的）")
                })?;
            LTy::Nested(id as u32)
        }
    })
}

/// 读出来的东西。`Text` 要调用方去 intern —— 这里没有 `Vm`，不碰堆。
pub enum Read {
    Int(i64),
    Float(f64),
    Text(String),
}

/// 按路径读一个值。`path` 形如 `x`、`inner.y`、`pts[2]`、`tags[0]`。
pub fn read(t: &[Layout], id: u32, buf: &[u8], path: &str) -> Result<Read, String> {
    let (off, ty) = resolve(t, id, path, buf.len())?;
    read_at(t, buf, off, ty)
}

pub fn read_at(t: &[Layout], buf: &[u8], off: usize, ty: &LTy) -> Result<Read, String> {
    // `c[N]` 整段读成文本是刚需：C 的 `char name[32]` 就是这么用的。
    if let LTy::Arr(inner, n) = ty {
        if matches!(**inner, LTy::U8) {
            let s = &buf[off..off + n];
            let cut = s.iter().position(|b| *b == 0).unwrap_or(s.len());
            return Ok(Read::Text(String::from_utf8_lossy(&s[..cut]).into_owned()));
        }
        return Err("这个字段是数组，要写下标（`a[0]`）".to_string());
    }
    let w = ty
        .scalar_width()
        .ok_or_else(|| "结构体字段要走 `a.b` 读到具体字段".to_string())?;
    let b = &buf[off..off + w];
    Ok(match ty {
        LTy::I8 => Read::Int(b[0] as i8 as i64),
        LTy::U8 => Read::Int(b[0] as i64),
        LTy::I16 => Read::Int(i16::from_ne_bytes([b[0], b[1]]) as i64),
        LTy::U16 => Read::Int(u16::from_ne_bytes([b[0], b[1]]) as i64),
        LTy::I32 => Read::Int(i32::from_ne_bytes([b[0], b[1], b[2], b[3]]) as i64),
        LTy::U32 => Read::Int(u32::from_ne_bytes([b[0], b[1], b[2], b[3]]) as i64),
        LTy::I64 => Read::Int(i64::from_ne_bytes(b.try_into().expect("8 字节"))),
        LTy::U64 | LTy::Ptr => Read::Int(u64::from_ne_bytes(b.try_into().expect("8 字节")) as i64),
        LTy::F32 => Read::Float(f32::from_ne_bytes([b[0], b[1], b[2], b[3]]) as f64),
        LTy::F64 => Read::Float(f64::from_ne_bytes(b.try_into().expect("8 字节"))),
        _ => {
            let _ = t;
            unreachable!("数组与嵌套上面已经处理")
        }
    })
}

/// 按路径写一个值。**越界一律报错**，不写半截。
///
/// `c[N]`（字符数组）不在这里写：它要一段字节，而那段字节在脚本侧的 `string`
/// 里，只有宿主层拿得到。宿主先 [`resolve`]，发现目标是 `c[N]` 就自己填，
/// 其余情况才调这里。
pub fn write(t: &[Layout], id: u32, buf: &mut [u8], path: &str, v: &Value) -> Result<(), String> {
    let (off, ty) = resolve(t, id, path, buf.len())?;
    write_at(buf, off, ty, path, v)
}

fn write_at(buf: &mut [u8], off: usize, ty: &LTy, path: &str, v: &Value) -> Result<(), String> {
    if let LTy::Arr(inner, n) = ty {
        if matches!(**inner, LTy::U8) {
            return Err(format!(
                "字段 `{path}` 是 `c[{n}]`，要写一段字节（宿主层处理）"
            ));
        }
        return Err(format!("字段 `{path}` 是数组，要写下标（`{path}[0]`）"));
    }
    let w = ty
        .scalar_width()
        .ok_or_else(|| format!("字段 `{path}` 是结构体，要写到具体子字段"))?;
    let int = match v {
        Value::Int(i) => Some(*i),
        Value::Float(f) => {
            if !matches!(ty, LTy::F32 | LTy::F64) {
                return Err(format!("字段 `{path}` 是整数，不接受 float"));
            }
            let _ = f;
            None
        }
        _ => None,
    };
    let dst = &mut buf[off..off + w];
    match (ty, v) {
        (LTy::F32, Value::Float(f)) => dst.copy_from_slice(&(*f as f32).to_ne_bytes()),
        (LTy::F64, Value::Float(f)) => dst.copy_from_slice(&f.to_ne_bytes()),
        (LTy::F32, Value::Int(i)) => dst.copy_from_slice(&(*i as f32).to_ne_bytes()),
        (LTy::F64, Value::Int(i)) => dst.copy_from_slice(&(*i as f64).to_ne_bytes()),
        (LTy::I8, _) => {
            let i = int.ok_or_else(|| format!("字段 `{path}` 要 `int`"))?;
            let o = i8::try_from(i).map_err(|_| range(path, i, "i8"))?;
            dst.copy_from_slice(&o.to_ne_bytes());
        }
        (LTy::U8, _) => {
            let i = int.ok_or_else(|| format!("字段 `{path}` 要 `int`"))?;
            let o = u8::try_from(i).map_err(|_| range(path, i, "u8"))?;
            dst[0] = o;
        }
        (LTy::I16, _) => {
            let i = int.ok_or_else(|| format!("字段 `{path}` 要 `int`"))?;
            let o = i16::try_from(i).map_err(|_| range(path, i, "i16"))?;
            dst.copy_from_slice(&o.to_ne_bytes());
        }
        (LTy::U16, _) => {
            let i = int.ok_or_else(|| format!("字段 `{path}` 要 `int`"))?;
            let o = u16::try_from(i).map_err(|_| range(path, i, "u16"))?;
            dst.copy_from_slice(&o.to_ne_bytes());
        }
        (LTy::I32, _) => {
            let i = int.ok_or_else(|| format!("字段 `{path}` 要 `int`"))?;
            let o = i32::try_from(i).map_err(|_| range(path, i, "i32"))?;
            dst.copy_from_slice(&o.to_ne_bytes());
        }
        (LTy::U32, _) => {
            let i = int.ok_or_else(|| format!("字段 `{path}` 要 `int`"))?;
            let o = u32::try_from(i).map_err(|_| range(path, i, "u32"))?;
            dst.copy_from_slice(&o.to_ne_bytes());
        }
        (LTy::I64, _) => {
            let i = int.ok_or_else(|| format!("字段 `{path}` 要 `int`"))?;
            dst.copy_from_slice(&i.to_ne_bytes());
        }
        (LTy::U64 | LTy::Ptr, _) => {
            let i = int.ok_or_else(|| format!("字段 `{path}` 要 `int`（或 `bytes` 由宿主层处理）"))?;
            dst.copy_from_slice(&(i as u64).to_ne_bytes());
        }
        (LTy::F32 | LTy::F64, _) => {
            return Err(format!("字段 `{path}` 是浮点，要 `float` 或 `int`"));
        }
        _ => return Err(format!("字段 `{path}` 的写入规则没覆盖")),
    }
    Ok(())
}

fn range(path: &str, v: i64, ty: &str) -> String {
    format!("字段 `{path}` 是 `{ty}`，{v} 装不下")
}

/// 路径 → (绝对偏移, 那个位置的类型)。宿主层要自己处理 `c[N]` 时先走这一步。
pub fn resolve<'a>(
    t: &'a [Layout],
    id: u32,
    path: &str,
    buf_len: usize,
) -> Result<(usize, &'a LTy), String> {
    let mut cur = t
        .get(id as usize)
        .ok_or_else(|| "布局登记号已失效".to_string())?;
    let mut off = 0usize;
    let segs: Vec<&str> = path.split('.').collect();
    for (si, seg) in segs.iter().enumerate() {
        let (fname, idxs) = split_index(seg)?;
        let f = cur
            .fields
            .iter()
            .find(|f| f.name == fname)
            .ok_or_else(|| {
                format!(
                    "布局 `{}` 没有字段 `{fname}`（有：{}）",
                    cur.name,
                    cur.fields
                        .iter()
                        .map(|f| f.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            })?;
        off += f.offset;
        let mut ty = &f.ty;
        for k in idxs {
            let LTy::Arr(inner, n) = ty else {
                return Err(format!("`{fname}` 不是数组，不能用 `[{k}]`"));
            };
            if k >= *n {
                return Err(format!("`{fname}` 只有 {n} 个元素，下标 {k} 越界"));
            }
            off += size_of(t, inner).unwrap_or(0) * k;
            ty = inner;
        }
        if si + 1 < segs.len() {
            match ty {
                LTy::Nested(nid) => {
                    cur = t
                        .get(*nid as usize)
                        .ok_or_else(|| "嵌套布局登记号已失效".to_string())?
                }
                _ => return Err(format!("`{fname}` 不是结构体，不能继续 `.`")),
            }
        } else {
            check(t, off, ty, buf_len)?;
            return Ok((off, ty));
        }
    }
    unreachable!("路径至少有一段")
}

fn check(t: &[Layout], off: usize, ty: &LTy, buf_len: usize) -> Result<(), String> {
    let n = size_of(t, ty).unwrap_or(0);
    if off + n > buf_len {
        return Err(format!(
            "缓冲越界：这段要 [{off}, {off}+{n})，缓冲只有 {buf_len} 字节"
        ));
    }
    Ok(())
}

fn split_index(seg: &str) -> Result<(&str, Vec<usize>), String> {
    let Some(open) = seg.find('[') else {
        return Ok((seg, Vec::new()));
    };
    let name = &seg[..open];
    let mut out = Vec::new();
    let mut rest = &seg[open..];
    while !rest.is_empty() {
        let Some(r) = rest.strip_prefix('[') else {
            return Err(format!("`{seg}` 里 `]` 后面还有东西"));
        };
        let close = r
            .find(']')
            .ok_or_else(|| format!("`{seg}` 的 `[` 没有配对的 `]`"))?;
        let n: usize = r[..close]
            .trim()
            .parse()
            .map_err(|_| format!("`{seg}` 的下标不是数字"))?;
        out.push(n);
        rest = &r[close + 1..];
    }
    Ok((name, out))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn specs(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[repr(C)]
    struct Point {
        x: i32,
        y: i32,
        z: f64,
    }

    /// 与 Rust 的 `#[repr(C)]` 对齐规则逐条对：布局算错了，这里第一个红。
    #[test]
    fn matches_repr_c() {
        let id = intern("Point", &specs(&["x:i32", "y:i32", "z:f64"])).unwrap();
        with(|t| {
            let l = &t[id as usize];
            assert_eq!(l.size, std::mem::size_of::<Point>());
            assert_eq!(l.align, std::mem::align_of::<Point>());
            let off = |n: &str| l.fields.iter().find(|f| f.name == n).unwrap().offset;
            assert_eq!(off("x"), std::mem::offset_of!(Point, x));
            assert_eq!(off("y"), std::mem::offset_of!(Point, y));
            assert_eq!(off("z"), std::mem::offset_of!(Point, z));
        });
    }

    #[repr(C)]
    struct Mixed {
        a: u8,
        b: i64,
        c: u8,
        d: [i32; 3],
    }

    #[test]
    fn padding_matches_repr_c() {
        let id = intern(
            "Mixed",
            &specs(&["a:u8", "b:i64", "c:u8", "d:i32[3]"]),
        )
        .unwrap();
        with(|t| {
            let l = &t[id as usize];
            assert_eq!(l.size, std::mem::size_of::<Mixed>());
            let off = |n: &str| l.fields.iter().find(|f| f.name == n).unwrap().offset;
            assert_eq!(off("a"), std::mem::offset_of!(Mixed, a));
            assert_eq!(off("b"), std::mem::offset_of!(Mixed, b));
            assert_eq!(off("c"), std::mem::offset_of!(Mixed, c));
            assert_eq!(off("d"), std::mem::offset_of!(Mixed, d));
        });
    }

    #[test]
    fn roundtrip_scalars_and_paths() {
        intern("Inner", &specs(&["u:u8", "w:i32"])).unwrap();
        let outer = intern("Outer", &specs(&["i:Inner", "pts:i32[2]"])).unwrap();
        with(|t| {
            let mut buf = vec![0u8; t[outer as usize].size];
            write(t, outer, &mut buf, "i.u", &Value::Int(7)).unwrap();
            write(t, outer, &mut buf, "i.w", &Value::Int(-2)).unwrap();
            write(t, outer, &mut buf, "pts[1]", &Value::Int(300)).unwrap();
            match read(t, outer, &buf, "i.u").unwrap() {
                Read::Int(v) => assert_eq!(v, 7),
                _ => panic!("类型不对"),
            }
            match read(t, outer, &buf, "i.w").unwrap() {
                Read::Int(v) => assert_eq!(v, -2),
                _ => panic!("类型不对"),
            }
            match read(t, outer, &buf, "pts[1]").unwrap() {
                Read::Int(v) => assert_eq!(v, 300),
                _ => panic!("类型不对"),
            }
            // 范围、下标、字段名
            assert!(write(t, outer, &mut buf, "i.u", &Value::Int(300)).is_err());
            assert!(read(t, outer, &buf, "pts[2]").is_err());
            assert!(read(t, outer, &buf, "nope").is_err());
            // 缓冲比布局小
            assert!(read(t, outer, &buf[..3], "i.w").is_err());
        });
    }

    #[repr(C)]
    struct Tagged {
        tag: [u8; 4],
        n: u32,
    }

    #[test]
    fn char_array_reads_as_text() {
        let id = intern("Tagged", &specs(&["tag:c[4]", "n:u32"])).unwrap();
        with(|t| {
            let mut buf = vec![0u8; t[id as usize].size];
            buf[0..3].copy_from_slice(b"abc");
            buf[3] = 0;
            match read(t, id, &buf, "tag").unwrap() {
                Read::Text(s) => assert_eq!(s, "abc"),
                _ => panic!("c[N] 该读成文本"),
            }
            let (off, _ty) = resolve(t, id, "tag", buf.len()).unwrap();
            assert_eq!(off, std::mem::offset_of!(Tagged, tag));
            // 整段写文本要宿主层做，这里只保证报错说清楚
            let e = write(t, id, &mut buf, "tag", &Value::Str(rua_core::GcRef::new(0, 0)))
                .expect_err("这里不该自己写文本");
            assert!(e.contains("c[4]"), "{e}");
            let (noff, _) = resolve(t, id, "n", buf.len()).unwrap();
            assert_eq!(noff, std::mem::offset_of!(Tagged, n));
        });
    }

    #[test]
    fn same_name_must_have_same_shape() {
        let a = intern("Dup", &specs(&["x:i32"])).unwrap();
        let b = intern("Dup", &specs(&["x:i32"])).unwrap();
        assert_eq!(a, b);
        assert!(intern("Dup", &specs(&["x:i64"])).is_err());
    }
}
