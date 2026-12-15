//! 指令定义。判别值是**约定的一部分**：反汇编、golden test、以后的 JIT 都按它对齐。

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Op {
    // ── 0x00 ──
    Nop = 0x00,

    // ── 0x01–0x0F 常量与移动 ──
    LoadConst = 0x01,
    Move = 0x02,
    LoadNone = 0x03,
    LoadBool = 0x04,

    // ── 0x10–0x1F 算术 / 位运算 ──
    Add = 0x10,
    Sub = 0x11,
    Mul = 0x12,
    Div = 0x13,
    Rem = 0x14,
    Neg = 0x15,
    BitAnd = 0x16,
    BitOr = 0x17,
    BitXor = 0x18,
    Shl = 0x19,
    Shr = 0x1A,

    // ── 0x20–0x2F 比较 / 逻辑 ──
    Eq = 0x20,
    Ne = 0x21,
    Lt = 0x22,
    Le = 0x23,
    Gt = 0x24,
    Ge = 0x25,
    Not = 0x26,

    // ── 0x30–0x3F 类型检查与转换 ──
    CheckType = 0x30,
    CheckNotNone = 0x31,
    ToInt = 0x32,
    ToFloat = 0x33,
    ToString = 0x34,
    TypeOf = 0x35,
    /// `a = dst(bool), b = src, aux = type_id`：对象类型是它吗。不匹配写 `false`，不抛错。
    /// `match` 的 struct 解构靠它做"不命中"判定（`CheckType` 是抛错的，不能用于模式匹配）。
    IsType = 0x36,
    /// `a = dst, b = src`：`await`（ADR-067）。取 Future 的值。
    /// 已完成的直接取；未完成的在单线程 executor 落地前报错，不阻塞。
    Await = 0x37,
    /// `a = dst, b = src`：把值包成**已完成**的 Future（ADR-067）。
    /// `async fn` 的每个返回出口都会先过这一条。
    MakeFuture = 0x38,

    // ── 0x40–0x4F 控制流 ──
    Jump = 0x40,
    JumpIf = 0x41,
    JumpIfNot = 0x42,
    Return = 0x43,
    ReturnNone = 0x44,

    // ── 0x50–0x5F 函数与调用 ──
    Call = 0x50,
    CallDyn = 0x51,
    /// 保留：v1 无闭包捕获，不生成这条指令。
    Closure = 0x52,
    /// `a = dst, b = 实参数, aux = 函数表下标`（与 `Call` 同一种布局）：**建协程，不执行函数体**（ADR-067）。
    /// 这是 `async fn` 的唯一调用形态 —— 真正跑起来要等 `Await` 驱动它。
    CallAsync = 0x53,

    // ── 0x60–0x6F 对象与字段 ──
    NewObject = 0x60,
    /// 仅用于对象字面量构造，编译期强制与 `NewObject` 同基本块相邻。
    InitField = 0x61,
    GetFieldDyn = 0x62,
    SetFieldDyn = 0x63,
    CheckLayout = 0x64,
    /// 按接收者描述符找方法再调。`a`=返回值槽，`b`=argc（含接收者），
    /// `aux`=方法名 `SymbolId`；接收者必须已经在 `a+1`。
    CallMethodDyn = 0x65,
    /// 按**静态下标**取字段：`a`=目标槽，`b`=对象，`c`=字段下标，`aux`=类型下标。
    ///
    /// `GetFieldDyn` 要在 `desc.fields` 里线性找名字（每次两次 `u32` 比较起步），
    /// 这条直接按下标取。只在编译期**静态类型确定、且布局与运行期同一个
    /// descriptor** 时才发射（`rua-compile` 的 `field_layout`），其余一律退回
    /// `GetFieldDyn` —— 所以这里的 `aux` 是可校验的，不是承诺。
    ///
    /// VM 仍然校验 `obj.desc` 与 `unit.types[aux]` 是同一份（指针相等）。校验
    /// 失败说明"编译期认定的类型"与"手上这个对象"对不上，那是产物与运行时不
    /// 配套的问题，直接报错而不是猜一个下标 —— 猜出来的字段值静默错，比报错
    /// 难查得多。
    LoadField = 0x66,
    /// 按**静态下标**写字段：`a`=对象，`b`=值，`c`=字段下标，`aux`=类型下标。
    ///
    /// 和 `LoadField` 同一套约定：只在不改对象布局、且编译期类型与运行期是同一个
    /// descriptor 时才发射，其余退回 `SetFieldDyn`。注意"不改布局"这一条对它更
    /// 关键 —— 读错字段只是拿到错误的值，**写错字段会破坏别人的数据**，所以
    /// `obj.desc` 与 `unit.types[aux]` 的指针校验在这里是必需项，不是保险。
    StoreField = 0x67,

    // ── 0x70–0x7F 数组与字典 ──
    NewArray = 0x70,
    ArrayGet = 0x71,
    ArraySet = 0x72,
    ArrayPush = 0x73,
    ArrayLen = 0x74,
    NewDict = 0x75,
    DictGet = 0x76,
    DictSet = 0x77,
    DictLen = 0x78,
    /// `a`=目标槽，`b`=dict，`c`=下标，`aux`：0 取键、1 取值。
    ///
    /// 按**插入顺序**的第 `c` 个存活项。字典没有按下标访问的语言级语法 ——
    /// 这条只服务 `as dict<K, V>` 的深验（ADR-032）：键与值都要逐项过 `IsType`，
    /// 而 `keys()` / `values()` 会先复制成数组、多两次分配。
    DictEntry = 0x7B,
    /// 多段拼接：`a`=目标槽，`b`=起始槽，`c`=段数。逐段 `ToString` 后
    /// **一次分配**拼出结果（设计文档 §2.7 的"字符串插值单次分配"）。
    ConcatN = 0x79,
    /// `?`：`a`=目标槽，`b`=被检查槽。
    ///
    /// - 值是失败的 `Result` → 原样上抛（等价 `Return b`）；
    /// - 值是 `None` → 上抛 `None`（等价 `ReturnNone`）；
    /// - 否则把载荷（`Result` 取 `value` 字段，普通值取自身）写进 `a`。
    ///
    /// 一条指令吃掉 `GetField + JumpIfNot + GetField`（ADR-007 §5）。
    TryPropagate = 0x7A,
    /// `let c: column<P> = []`：按类型标注建一组**空**列（ADR-090 §6）。
    ///
    /// `a`=目标槽，`aux`=类型表下标。空数组翻不了列 —— 没有行能告诉它形状 ——
    /// 所以这是唯一一条"运行期形状取自标注、而非取自值"的构造路径。少了它，
    /// 想先备一个空列再逐帧 `push` 就写不出来。
    NewColumn = 0x7C,

    // ── 0x80–0x8F 模块与全局 ──
    LoadModule = 0x80,
    LoadGlobal = 0x81,
    StoreGlobal = 0x82,
    LoadMember = 0x83,

    // ── 0x90–0x9F 杂项 ──
    Panic = 0x90,
    GcCheck = 0x91,
}

impl Op {
    /// 反汇编助记符。与设计文档 §8.5 的表格逐行对应。
    pub const fn mnemonic(self) -> &'static str {
        match self {
            Op::Nop => "Nop",
            Op::LoadConst => "LoadConst",
            Op::Move => "Move",
            Op::LoadNone => "LoadNone",
            Op::LoadBool => "LoadBool",
            Op::Add => "Add",
            Op::Sub => "Sub",
            Op::Mul => "Mul",
            Op::Div => "Div",
            Op::Rem => "Rem",
            Op::Neg => "Neg",
            Op::BitAnd => "BitAnd",
            Op::BitOr => "BitOr",
            Op::BitXor => "BitXor",
            Op::Shl => "Shl",
            Op::Shr => "Shr",
            Op::Eq => "Eq",
            Op::Ne => "Ne",
            Op::Lt => "Lt",
            Op::Le => "Le",
            Op::Gt => "Gt",
            Op::Ge => "Ge",
            Op::Not => "Not",
            Op::CheckType => "CheckType",
            Op::CheckNotNone => "CheckNotNone",
            Op::ToInt => "ToInt",
            Op::ToFloat => "ToFloat",
            Op::ToString => "ToString",
            Op::TypeOf => "TypeOf",
            Op::IsType => "IsType",
            Op::Await => "Await",
            Op::MakeFuture => "MakeFuture",
            Op::Jump => "Jump",
            Op::JumpIf => "JumpIf",
            Op::JumpIfNot => "JumpIfNot",
            Op::Return => "Return",
            Op::ReturnNone => "ReturnNone",
            Op::Call => "Call",
            Op::CallDyn => "CallDyn",
            Op::Closure => "Closure",
            Op::CallAsync => "CallAsync",
            Op::NewObject => "NewObject",
            Op::InitField => "InitField",
            Op::GetFieldDyn => "GetFieldDyn",
            Op::SetFieldDyn => "SetFieldDyn",
            Op::CheckLayout => "CheckLayout",
            Op::CallMethodDyn => "CallMethodDyn",
            Op::LoadField => "LoadField",
            Op::StoreField => "StoreField",
            Op::NewArray => "NewArray",
            Op::ArrayGet => "ArrayGet",
            Op::ArraySet => "ArraySet",
            Op::ArrayPush => "ArrayPush",
            Op::ArrayLen => "ArrayLen",
            Op::NewDict => "NewDict",
            Op::DictGet => "DictGet",
            Op::DictSet => "DictSet",
            Op::DictLen => "DictLen",
            Op::DictEntry => "DictEntry",
            Op::ConcatN => "ConcatN",
            Op::NewColumn => "NewColumn",
            Op::TryPropagate => "TryPropagate",
            Op::LoadModule => "LoadModule",
            Op::LoadGlobal => "LoadGlobal",
            Op::StoreGlobal => "StoreGlobal",
            Op::LoadMember => "LoadMember",
            Op::Panic => "Panic",
            Op::GcCheck => "GcCheck",
        }
    }

    /// 该指令在 profile 旁表里是否有意义（设计文档 §8.5 末节）。
    pub const fn profiles(self) -> bool {
        matches!(
            self,
            Op::Add
                | Op::Sub
                | Op::Mul
                | Op::Div
                | Op::Rem
                | Op::Eq
                | Op::Ne
                | Op::Lt
                | Op::Le
                | Op::Gt
                | Op::Ge
                | Op::Call
                | Op::CallDyn
                | Op::GetFieldDyn
                | Op::SetFieldDyn
                | Op::ArrayGet
                | Op::DictGet
        )
    }
}

/// 操作码编号空间的大小。直方图按 `op as usize` 索引，所以是 256 而不是 62。
pub const OP_COUNT: usize = 256;

/// 从字节还原操作码：`.ruab` 反序列化用。编号空间见 ADR-005。
///
/// 只认声明过的编号，其余一律 `None` —— 镜像来自别的版本时宁可报"未知指令"，
/// 也不要把一个陌生字节 `transmute` 成某个碰巧有效的操作码。
pub fn from_u8(b: u8) -> Option<Op> {
    match b {
        0x00 => Some(Op::Nop),
        0x01 => Some(Op::LoadConst),
        0x02 => Some(Op::Move),
        0x03 => Some(Op::LoadNone),
        0x04 => Some(Op::LoadBool),
        0x10 => Some(Op::Add),
        0x11 => Some(Op::Sub),
        0x12 => Some(Op::Mul),
        0x13 => Some(Op::Div),
        0x14 => Some(Op::Rem),
        0x15 => Some(Op::Neg),
        0x16 => Some(Op::BitAnd),
        0x17 => Some(Op::BitOr),
        0x18 => Some(Op::BitXor),
        0x19 => Some(Op::Shl),
        0x1A => Some(Op::Shr),
        0x20 => Some(Op::Eq),
        0x21 => Some(Op::Ne),
        0x22 => Some(Op::Lt),
        0x23 => Some(Op::Le),
        0x24 => Some(Op::Gt),
        0x25 => Some(Op::Ge),
        0x26 => Some(Op::Not),
        0x30 => Some(Op::CheckType),
        0x31 => Some(Op::CheckNotNone),
        0x32 => Some(Op::ToInt),
        0x33 => Some(Op::ToFloat),
        0x34 => Some(Op::ToString),
        0x35 => Some(Op::TypeOf),
        0x36 => Some(Op::IsType),
        0x37 => Some(Op::Await),
        0x38 => Some(Op::MakeFuture),
        0x40 => Some(Op::Jump),
        0x41 => Some(Op::JumpIf),
        0x42 => Some(Op::JumpIfNot),
        0x43 => Some(Op::Return),
        0x44 => Some(Op::ReturnNone),
        0x50 => Some(Op::Call),
        0x51 => Some(Op::CallDyn),
        0x52 => Some(Op::Closure),
        0x53 => Some(Op::CallAsync),
        0x60 => Some(Op::NewObject),
        0x61 => Some(Op::InitField),
        0x62 => Some(Op::GetFieldDyn),
        0x63 => Some(Op::SetFieldDyn),
        0x64 => Some(Op::CheckLayout),
        0x65 => Some(Op::CallMethodDyn),
        0x66 => Some(Op::LoadField),
        0x67 => Some(Op::StoreField),
        0x70 => Some(Op::NewArray),
        0x71 => Some(Op::ArrayGet),
        0x72 => Some(Op::ArraySet),
        0x73 => Some(Op::ArrayPush),
        0x74 => Some(Op::ArrayLen),
        0x75 => Some(Op::NewDict),
        0x76 => Some(Op::DictGet),
        0x77 => Some(Op::DictSet),
        0x78 => Some(Op::DictLen),
        0x7B => Some(Op::DictEntry),
        0x79 => Some(Op::ConcatN),
        0x7A => Some(Op::TryPropagate),
        0x7C => Some(Op::NewColumn),
        0x80 => Some(Op::LoadModule),
        0x81 => Some(Op::LoadGlobal),
        0x82 => Some(Op::StoreGlobal),
        0x83 => Some(Op::LoadMember),
        0x90 => Some(Op::Panic),
        0x91 => Some(Op::GcCheck),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opcode_numbers_are_stable() {
        assert_eq!(Op::Nop as u8, 0x00);
        assert_eq!(Op::LoadConst as u8, 0x01);
        assert_eq!(Op::Add as u8, 0x10);
        assert_eq!(Op::Not as u8, 0x26);
        assert_eq!(Op::Return as u8, 0x43);
        assert_eq!(Op::Closure as u8, 0x52);
        assert_eq!(Op::DictLen as u8, 0x78);
        assert_eq!(Op::GcCheck as u8, 0x91);
    }

    #[test]
    fn every_declared_opcode_roundtrips_through_its_byte() {
        let mut seen = 0;
        for b in 0u16..=255 {
            if let Some(op) = crate::op::from_u8(b as u8) {
                seen += 1;
                assert_eq!(op as u8, b as u8, "the number must round-trip");
            }
        }
        assert_eq!(seen, 68, "update this count whenever the opcode set changes");
    }
}
