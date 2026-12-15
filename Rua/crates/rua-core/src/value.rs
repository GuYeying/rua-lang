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

    /// 打一个 16 位标签（放在 40..56 位的空闲区），`Arena` 看不见它。
    ///
    /// 目前只有 `Value::Host` 用：句柄的槽号是**每个 `Vm` 自己的**下标，同一个
    /// `GcRef` 扔进另一个 VM 会正好落在一个真实存在的槽上。标签就是"这是谁的
    /// 句柄"，`index()` / `generation()` 都不受影响，所以 aena 的存取照旧。
    ///
    /// 用 16 位而不是全局唯一：这是**防误用**，不是安全边界。真要撞上得同时活着
    /// 六万多个 VM 还互相传句柄 —— 到那时也已经先撞上别的限制了。
    pub const fn with_tag(self, tag: u16) -> Self {
        Self(self.0 | ((tag as u64) << 40))
    }

    /// 上面那个标签，没打过就是 0。
    pub const fn tag(self) -> u16 {
        (self.0 >> 40) as u16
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
    // 编号 12-16 曾给 c_function / bytes / layout / c_ptr 用（ADR-069~076），已随 ctypes 一起移除。
    /// 带环境的匿名函数（ADR-082）。**类型面上是 `function`**，见 `Vm::is_of_type`。
    Closure = 12,
    /// 宿主对象的句柄（`#[rua::handle]`）。载荷是一个 `GcRef`，指向 `Vm` 的
    /// 宿主对象槽 —— 脚本侧看到的是"同一个东西"，不是一份拷贝。
    ///
    /// 这是 `#[rua::ty]`（值投影）的对偶：值投影适合数据记录，这个适合资源与
    /// 身份（`File` / `TcpStream` / 任何不可 `Clone` 或带 `Drop` 的类型）。
    ///
    /// 编号 13 是 ctypes 删除后空出来的，**放在末尾**：前面每个 variant 的 tag
    /// 都已写进 JIT / AOT 的机器码，动一个就换一次 ABI。这是**扩展**不是重排：
    /// `Value` 仍是 16 字节，`tag@0` / `payload@8` 不变。
    Host = 13,
    /// 连续 `f64` 缓冲（`bytes`）。载荷和 `Host` 一样是宿主槽的 `GcRef`，
    /// 区别在**语义**：对它的下标读写直接落到 `RefCell<Vec<f64>>`，不经过
    /// 字段查找，也不把元素装箱成 `Value`。
    ///
    /// 为什么单独一个变体而不是复用 `Host`：`ArrayGet` / `ArraySet` 是热指令，
    /// 每次都要 `downcast` 一次 `Any` 太贵。tag 分开之后，分派处一次比较就能
    /// 走快路径。
    ///
    /// 编号 14 是 `Host` 之后的下一个空位。前面每个 tag 都进了 AOT 机器码，
    /// 只能往后加，不能插队。
    Bytes = 14,
    /// 列式容器 `column<P>`（ADR-090）：同一个 struct 的每个字段各存一列。
    ///
    /// 和 `Array` 的区别只有**存储顺序**：`array<P>` 是"一行挨着一行"，
    /// 这个是"一列挨着一列"。读一整列是连续内存，读一整行要跨 N 段。
    ///
    /// 它不是 `array` 的别名，语义也不同：**下标读出来是一份拷贝**，
    /// 改它不会回写（那是行式对象才有的身份语义）。
    Column = 15,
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
            12 => Kind::Closure,
            13 => Kind::Host,
            14 => Kind::Bytes,
            15 => Kind::Column,
            _ => return None,
        })
    }

    /// 是否是需要 GC 管理的堆对象分类。
    pub const fn is_heap(self) -> bool {
        matches!(
            self,
            Kind::Str
                | Kind::Array
                | Kind::Dict
                | Kind::Object
                | Kind::Future
                | Kind::Closure
                | Kind::Host
                | Kind::Bytes
                | Kind::Column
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
    /// 捕获了外层变量的匿名函数（ADR-082）。
    ///
    /// 和 `Func` 的区别只有一个：它带一份**按值快照**的环境。类型面上它就是
    /// 函数（`Kind::Closure` 在 `is_of_type` 里按 `function` 判），只是表示
    /// 上多一个堆对象 —— 环境要跟着 GC 走，所以挂在 arena 里而不是塞进
    /// `FuncRef`。
    ///
    /// 编号 12 是 ctypes（ADR-069~076）删除后空出来的，**放在末尾**：前面
    /// 每个 variant 的 tag 都已写进 JIT / AOT 的机器码，动一个就换一次 ABI。
    Closure(GcRef),
    /// 宿主对象句柄（`#[rua::handle]`）。载荷是 8 字节的 `GcRef`，所以
    /// **布局一个字节都没变** —— 只是多了一个 tag 值，`size_of` 仍是 16。
    ///
    /// 语义上和前面几个 heap 变体的差别：它们指向 `Vm` 内部 arena，这个指向
    /// `Vm::hosts` 里的宿主对象槽 —— 槽里是 `Rc<dyn Any>`，活多久由 GC 决定。
    Host(GcRef),
    /// 连续 64 缓冲。载荷指向 Vm::host_slots 里一个
    /// Rc<RefCell<Vec<f64>>>。
    Bytes(GcRef),
    /// 列式容器 `column<P>`（ADR-090）。载荷指向 `Vm::columns` 里的一个列组 ——
    /// 每个字段一列，行数由列长给出。
    ///
    /// 加在末尾，理由同 `Host` / `Bytes`：前面的 tag 都写进了 AOT 机器码。
    Column(GcRef),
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
            Value::Closure(_) => Kind::Closure,
            Value::Host(_) => Kind::Host,
            Value::Bytes(_) => Kind::Bytes,
            Value::Column(_) => Kind::Column,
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
            | Value::Closure(r) => Some(*r),
            Value::Host(r) => Some(*r),
            Value::Bytes(r) => Some(*r),
            Value::Column(r) => Some(*r),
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
        assert_eq!(Kind::Closure as u8, 12);
        // 13 是 `Host`：加在末尾，前面每一个都不能动。
        assert_eq!(Kind::Host as u8, 13);
        assert_eq!(Kind::from_u8(13), Some(Kind::Host));
    }

    /// `Host` 只多了一个 tag 值，布局没动。
    ///
    /// 注意这里断的是 **12** 而不是 `Kind::Host as u8`（13）：`Value` 的 tag 是
    /// variant 序号，`Kind` 是逻辑分类，两套编号从 `Str` 起就错位（`Value` 里
    /// 没有 `Number` 这个 variant）。判定类型只能走 `Value::kind()`，不能拿
    /// `Kind as u8` 直接和 tag 比。
    #[test]
    fn host_variant_keeps_the_layout() {
        fn dump(v: Value) -> [u8; 16] {
            // SAFETY: 同 `tag_at_0_payload_at_8`，按字节读。
            unsafe { core::mem::transmute(v) }
        }
        let r = GcRef::new(42, 5);
        let b = dump(Value::Host(r));
        assert_eq!(b[Value::TAG_OFFSET], 12, "Host is the 13th variant (0-based)");
        assert_eq!(&b[Value::PAYLOAD_OFFSET..], &r.0.to_le_bytes());
        assert_eq!(core::mem::size_of::<Value>(), 16);
        assert_eq!(Value::Host(r).kind(), Kind::Host);
    }

    #[test]
    fn only_arena_kinds_are_heap() {
        assert!(Kind::Str.is_heap());
        assert!(!Kind::Float.is_heap());
        assert!(Kind::Host.is_heap(), "host objects must be traced by the GC");
    }

    #[test]
    fn gcref_packs_index_and_generation() {
        let r = GcRef::new(7, 3);
        assert_eq!(r.index(), 7);
        assert_eq!(r.generation(), 3);
    }
}

