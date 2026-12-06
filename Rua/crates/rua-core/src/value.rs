//! 值的表示。
//!
//! `Value` 的尺寸（16 字节）是全项目最底层的约定：寄存器槽位宽度、栈帧大小、
//! 缓存行为全部依赖它。测试里钉死，改动必须是一次显式的架构变更。

use core::fmt;

/// arena 引用：低 32 位索引 + 高 8 位代际位。
///
/// 不存裸指针，原因见设计文档 §4.3：代际位用于检测悬垂，且便于将来压缩。
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct GcRef(u64);

impl GcRef {
    pub const fn new(index: u32, generation: u8) -> Self {
        Self(((generation as u64) << 32) | index as u64)
    }

    pub const fn index(self) -> u32 {
        self.0 as u32
    }

    pub const fn generation(self) -> u8 {
        (self.0 >> 32) as u8
    }
}

impl fmt::Debug for GcRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{}(g{})", self.index(), self.generation())
    }
}

/// 函数表下标。
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct FuncRef(pub u32);

/// 类型编号，与 `ClassDescriptor::type_id` 同一编号空间。
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct TypeId(pub u32);

/// 外部函数指针的登记号（ADR-069 / ADR-070）。
///
/// 载荷是**进程级登记表**的下标，不是地址本身：地址在 `rua-vm` 的
/// `native` 表里，和调用约定、签名放在一起。值里只放一个 u32 的好处是
/// 它和 `Func` 一样是个纯数字 —— 不碰堆、不用 GC、也不进 `Wire`。
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct CFuncRef(pub u32);

/// 结构体布局的登记号（ADR-072）。
///
/// 和 [`CFuncRef`] 同一类东西：布局是**进程级的只读表**里的一项（字段名、
/// 偏移、宽度），值里只放一个 u32 —— 不碰堆、不用 GC。
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct LayoutRef(pub u32);

/// 值的粗粒度分类（u8）。
///
/// 判别编号是**约定的一部分**：指令分派、profile 槽、GC 扫描都按这些数字归类，
/// 不要重排。堆对象的具体类型不在这里，走 `ClassDescriptor::type_id`。
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Kind {
    None = 0,
    Bool = 1,
    Int = 2,
    Float = 3,
    Number = 4,
    Str = 5,
    Array = 6,
    Dict = 7,
    Object = 8,
    Func = 9,
    Type = 10,
    Future = 11,
    /// 外部（C）函数指针。**不是**堆对象：载荷是登记表下标。
    CFunc = 12,
    /// 字节缓冲（ADR-071）：`ctypes::buffer(n)`。
    ///
    /// 是**堆对象**——载荷是 `Arena<Vec<u8>>` 的 `GcRef`，由 GC 管理。
    /// 与 `c_function` 的分工：那个是"一段机器码在哪"，这个是"一块内存"。
    Bytes = 13,
    /// 结构体布局（ADR-072）：`ctypes::layout("Point", [...])`。
    ///
    /// **不是**堆对象：和 `CFunc` 一样是登记表下标（布局是只读的，
    /// 生命周期与进程相同）。
    Layout = 14,
    /// 指针（ADR-074）：`ctypes::buffer(n).at(off)`。
    ///
    /// 载荷是 `(缓冲的 GcRef, 偏移)`，**不是地址**。地址由宿主在封送时算出来，
    /// 脚本永远拿不到；GC 顺着 `GcRef` 标那块缓冲，所以指针活着，内存就活着。
    CPtr = 15,
    /// 外部地址（ADR-076）：C 返回给我们的指针，不在本进程的 `Arena` 里。
    ///
    /// 载荷**就是**那个 64 位地址。它是 `CPtr` 的第二种运行期形态 —— 同一个
    /// 静态类型 `c_ptr`，两种来源：`buf.at(off)`（`CPtr`，GC 认）与 C 的返回值
    /// （这里，GC 不管）。
    ExtPtr = 16,
}

impl Kind {
    /// 从判别编号还原。用于 profile 旁表的解码与诊断输出。
    pub const fn from_u8(v: u8) -> Option<Kind> {
        Some(match v {
            0 => Kind::None,
            1 => Kind::Bool,
            2 => Kind::Int,
            3 => Kind::Float,
            4 => Kind::Number,
            5 => Kind::Str,
            6 => Kind::Array,
            7 => Kind::Dict,
            8 => Kind::Object,
            9 => Kind::Func,
            10 => Kind::Type,
            11 => Kind::Future,
            12 => Kind::CFunc,
            13 => Kind::Bytes,
            14 => Kind::Layout,
            15 => Kind::CPtr,
            16 => Kind::ExtPtr,
            _ => return None,
        })
    }

    /// 是否是需要 GC 管理的堆对象分类。
    pub const fn is_heap(self) -> bool {
        matches!(
            self,
            Kind::Str | Kind::Array | Kind::Dict | Kind::Object | Kind::Future | Kind::Bytes
        )
    }
}

/// 值的表示。
///
/// 布局是**对外契约**：`#[repr(C, u8)]` 保证 `tag: u8` 在偏移 0、载荷在偏移 8，
/// 总长 16。JIT（ADR-046）与 AOT（ADR-047）生成的机器码按这两个偏移读写槽位，
/// 不做运行期探查——所以这个 `repr` 不能拿掉，改了就等于改了 ABI。
#[repr(C, u8)]
#[derive(Clone, Debug)]
pub enum Value {
    None,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(GcRef),
    Array(GcRef),
    Dict(GcRef),
    Object(GcRef),
    Func(FuncRef),
    Type(TypeId),
    /// 预留：v1 不实现 async，但值分类先占位，避免以后重排编号。
    Future(GcRef),
    /// 外部函数指针（ADR-069）：载荷是进程级登记表的下标，见 [`CFuncRef`]。
    ///
    /// 它**不能**过 `Wire`（ADR-065）：地址只在当前进程有效，扔给池线程去调
    /// 就是拿着别人的地址跑机器码。所以跨线程的地方会明确拒绝它。
    CFunc(CFuncRef),
    /// 字节缓冲（ADR-071）：`ctypes::buffer(n)`，载荷指向 `Arena<Vec<u8>>`。
    ///
    /// 脚本永远拿不到裸指针 —— 只有 `ctypes` 封送时在内部取一次交给 C。
    /// 它**不能**过 `Wire`：缓冲区在某个 `Vm` 的堆里，别的线程要的是自己那份。
    Bytes(GcRef),
    /// 结构体布局（ADR-072）：载荷是进程级布局表的下标，见 [`LayoutRef`]。
    Layout(LayoutRef),
    /// 指针（ADR-074）：`(缓冲, 偏移)`，见 [`CPtrRef`]。
    ///
    /// 为什么不存裸地址：地址是"这一刻的 `Vec<u8>` 首地址 + 偏移"，缓冲一旦被
    /// GC 回收，那个整数就悬垂了。存缓冲引用的话，指针自己就是一条根 —— 它
    /// 活着，那块内存就收不走。
    CPtr(CPtrRef),
    /// 外部地址（ADR-076）：C 返回的指针，载荷就是那个 64 位地址。
    ///
    /// 和 `CPtr` 是**同一个静态类型**（`c_ptr`）的两种运行期形态：
    ///
    /// - `CPtr`：指向我们 `Arena` 里的缓冲，GC 顺着它标内存，指针活着内存就活着；
    /// - `ExtPtr`：指向别人的内存（`fopen` 的 `FILE*`、`sqlite3*`、`getenv` 的
    ///   `char*`）。GC 不管它 —— 那块内存的生死在 C 那边，我们只有个地址。
    ///
    /// 不能过 `Wire`：地址只在当前进程有意义。也不能用 `bytes` 的读写方法：
    /// 我们不知道它有多长。
    ExtPtr(u64),
}

/// 指针载荷（ADR-074）：把 `(缓冲, 偏移)` 压进一个 `u64`。
///
/// 为什么不写成 `CPtr(GcRef, u32)`：`Value` 必须正好 16 字节（`SLOT_SIZE`），
/// 而 `repr(C, u8)` 下"tag + 两个字段"的载荷会被对齐到 16，整个枚举变 24，
/// JIT / AOT 那边 `slot * 16` 的寻址当场全错。所以载荷只能是一个 `u64`。
///
/// 布局：`[index:32][generation:8][offset:24]`。偏移 24 位 = 16 MiB，
/// 所以 `BUFFER_LIMIT` 同步降到 16 MiB —— 一块交给 C 的结构就不该超过这个
/// 量级，真要更大是分块的事，不是把指针加宽的事。
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct CPtrRef(u64);

impl CPtrRef {
    pub fn new(r: GcRef, off: u32) -> Self {
        debug_assert!(off < (1 << 24), "指针偏移超出 24 位");
        Self(r.0 | ((off as u64) << 40))
    }

    /// 指着的那块缓冲。GC 与封送都从这里取。
    pub const fn gc(self) -> GcRef {
        GcRef(self.0 & 0x0000_00FF_FFFF_FFFF)
    }

    pub const fn offset(self) -> u32 {
        (self.0 >> 40) as u32
    }
}

impl Value {
    pub const NONE: Value = Value::None;

    /// 槽位宽度。机器码按它算 `slot * SLOT_SIZE` 的字节偏移。
    pub const SLOT_SIZE: usize = 16;
    /// 判别字节的偏移（`Kind` 的编号就写在这里）。
    pub const TAG_OFFSET: usize = 0;
    /// 载荷的偏移。`Int` / `Float` / `GcRef` 占满 8 字节，`Bool` 只用最低字节。
    pub const PAYLOAD_OFFSET: usize = 8;

    pub fn kind(&self) -> Kind {
        match self {
            Value::None => Kind::None,
            Value::Bool(_) => Kind::Bool,
            Value::Int(_) => Kind::Int,
            Value::Float(_) => Kind::Float,
            Value::Str(_) => Kind::Str,
            Value::Array(_) => Kind::Array,
            Value::Dict(_) => Kind::Dict,
            Value::Object(_) => Kind::Object,
            Value::Func(_) => Kind::Func,
            Value::Type(_) => Kind::Type,
            Value::Future(_) => Kind::Future,
            Value::CFunc(_) => Kind::CFunc,
            Value::Bytes(_) => Kind::Bytes,
            Value::Layout(_) => Kind::Layout,
            Value::CPtr(_) => Kind::CPtr,
            Value::ExtPtr(_) => Kind::ExtPtr,
        }
    }

    pub fn is_none(&self) -> bool {
        matches!(self, Value::None)
    }

    /// 取出堆引用；非堆值返回 `None`。
    pub fn gc_ref(&self) -> Option<GcRef> {
        match self {
            Value::Str(r)
            | Value::Array(r)
            | Value::Dict(r)
            | Value::Object(r)
            | Value::Future(r)
            | Value::Bytes(r) => Some(*r),
            // 指针的载荷是"指着哪块缓冲"（ADR-074）：GC 必须顺着它标。
            Value::CPtr(p) => Some(p.gc()),
            _ => None,
        }
    }
}

/// 数字字面量的默认类型：整数字面量一律 `int`，小数字面量一律 `float`。
/// 这不是"类型推导"，是语法层就能定的事实（设计文档 §11.1）。
impl Value {
    pub fn as_int(&self) -> Option<i64> {
        match self {
            Value::Int(v) => Some(*v),
            _ => None,
        }
    }

    pub fn as_float(&self) -> Option<f64> {
        match self {
            Value::Float(v) => Some(*v),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn value_is_16_bytes() {
        assert_eq!(core::mem::size_of::<Value>(), 16);
        assert_eq!(core::mem::align_of::<Value>(), 8);
        assert_eq!(core::mem::size_of::<Value>(), Value::SLOT_SIZE);
    }

    /// JIT / AOT 的机器码直接按偏移读写槽位，**不**做运行期探查。
    /// 所以这条测试是那一整层的 ABI 断言：`repr` 换了、字段顺序换了，
    /// 这里必须红。
    #[test]
    fn tag_at_0_payload_at_8() {
        fn dump(v: Value) -> [u8; 16] {
            // SAFETY: `Value` 是 16 字节的 `repr(C, u8)` 枚举，没有内部指针，
            // 按字节复制只是读。
            unsafe { core::mem::transmute(v) }
        }

        let b = dump(Value::Int(0x0102_0304_0506_0708));
        assert_eq!(b[Value::TAG_OFFSET], Kind::Int as u8);
        assert_eq!(
            &b[Value::PAYLOAD_OFFSET..],
            &0x0102_0304_0506_0708u64.to_le_bytes()
        );

        let b = dump(Value::Float(1.5));
        assert_eq!(b[Value::TAG_OFFSET], Kind::Float as u8);
        assert_eq!(&b[Value::PAYLOAD_OFFSET..], &1.5f64.to_le_bytes());

        let b = dump(Value::Bool(true));
        assert_eq!(b[Value::TAG_OFFSET], Kind::Bool as u8);
        assert_eq!(b[Value::PAYLOAD_OFFSET], 1);

        let b = dump(Value::None);
        assert_eq!(b[Value::TAG_OFFSET], Kind::None as u8);
    }

    #[test]
    fn kind_numbers_are_stable() {
        assert_eq!(Kind::None as u8, 0);
        assert_eq!(Kind::Int as u8, 2);
        assert_eq!(Kind::Type as u8, 10);
        assert_eq!(Kind::Future as u8, 11);
        assert_eq!(Kind::CFunc as u8, 12);
        assert_eq!(Kind::Bytes as u8, 13);
    }

    #[test]
    fn bytes_is_a_heap_kind() {
        assert!(Kind::Bytes.is_heap());
        assert!(!Kind::CFunc.is_heap());
    }

    #[test]
    fn gcref_packs_index_and_generation() {
        let r = GcRef::new(7, 3);
        assert_eq!(r.index(), 7);
        assert_eq!(r.generation(), 3);
    }
}
