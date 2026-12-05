//! 机器码生成（ADR-046 / ADR-047）。
//!
//! 形状：**每条字节码一条 Cranelift 基本块**，块尾跳下一块。热指令（`Move` /
//! `LoadConst` / 整数算术 / 整数比较 / 条件跳）在块内直接展开成机器码；其余
//! 调 helper —— helper 里跑的就是解释器那份 `arith` / `compare` / `call_*`，
//! 所以语义不分叉。
//!
//! 这一层只依赖 `cranelift_module::Module`，**不依赖 JIT 也不依赖 AOT**：
//! 同一份代码生成喂 `JITModule` 就是 JIT，喂 `ObjectModule` 就是 AOT。
//! 两种后端各自只剩两行自己的事：`finalize` 与"怎么把入口地址交出去"。
//!
//! 槽位布局**不探测**：`Value` 是 `repr(C, u8)`（`rua-core::value`），标签字节
//! 在偏移 0、载荷在偏移 8、槽宽 16，这三条是编译期常量。

use rua_bytecode::op::Op;
use rua_bytecode::unit::Unit;

pub mod emit;

pub use emit::emit;

// ---------------------------------------------------------------------------
// helper 的符号名
// ---------------------------------------------------------------------------

/// helper 的名字表。**IR、JIT 的符号表、AOT 的链接符号三方共用这一张。**
///
/// 名字带 `rua_` 前缀是因为 AOT 产物要以外部符号的身份**进链接器**：`h_move`
/// 这种名字在全局符号空间里迟早撞上别人。JIT 不需要前缀（它的符号表是进程内
/// 私有的），但两边共用一个名字才不会出现"JIT 能跑、AOT 链接不上"。
///
/// 顺序不重要，**名字必须与 `rua-vm` 里 `export_name` 写的完全一致**。
pub const HELPERS: &[&str] = &[
    "rua_h_stack_ptr",
    "rua_h_gccheck",
    "rua_h_steps",
    "rua_h_check_type",
    "rua_h_move",
    "rua_h_const",
    "rua_h_load_none",
    "rua_h_load_bool",
    "rua_h_arith",
    "rua_h_unary",
    "rua_h_compare",
    "rua_h_jumpif",
    "rua_h_ret",
    "rua_h_ret_none",
    "rua_h_call",
    "rua_h_call_dyn",
];

// ---------------------------------------------------------------------------
// 支持面
// ---------------------------------------------------------------------------

/// 这条指令能不能编。
///
/// 判据不是"难不难"，而是"**能不能只用 helper 表达、不碰 frames**"。
/// 数组 / 对象 / 字典 / 闭包 / 字符串拼接一律不进第一版：它们的 arm 里要读
/// `unit` 的 descriptor、要推帧、要抛带跨度的错，收益却不在热路径上。
pub fn supported(op: Op) -> bool {
    matches!(
        op,
        Op::Nop
            | Op::GcCheck
            | Op::Move
            | Op::LoadConst
            | Op::LoadNone
            | Op::LoadBool
            | Op::Add
            | Op::Sub
            | Op::Mul
            | Op::Div
            | Op::Rem
            | Op::BitAnd
            | Op::BitOr
            | Op::BitXor
            | Op::Shl
            | Op::Shr
            | Op::Neg
            | Op::Not
            | Op::Eq
            | Op::Ne
            | Op::Lt
            | Op::Le
            | Op::Gt
            | Op::Ge
            | Op::Jump
            | Op::JumpIf
            | Op::JumpIfNot
            | Op::Call
            | Op::CallDyn
            | Op::CheckType
            | Op::Return
            | Op::ReturnNone
    )
}

/// 这些指令不调 helper，直接在块内展开。
pub fn is_inline(op: Op) -> bool {
    matches!(
        op,
        Op::Nop
            | Op::Move
            | Op::LoadConst
            | Op::LoadNone
            | Op::LoadBool
            | Op::Add
            | Op::Sub
            | Op::Mul
            | Op::Eq
            | Op::Ne
            | Op::Lt
            | Op::Le
            | Op::Gt
            | Op::Ge
            | Op::Jump
            | Op::JumpIf
            | Op::JumpIfNot
    )
}

/// 编进来值不值：只有"大部分指令能在机器码里就地算完"的函数才编。
///
/// 全走 helper 的函数编了**更慢** —— 每条指令多一次调用，还要多付一次入口
/// 的栈指针重取。实测（ADR-046 §4）：`04_fib` 那种函数体几乎全是调用的，
/// 编了只有解释器的 0.83 倍。这一档的承诺是"不劣化"，所以先算账再编。
///
/// AOT 复用同一个判据：它衡量的是"这段代码合不合适变成机器码"，与
/// 什么时候编无关。
pub const INLINE_PCT: usize = 55;

/// 能不能编：函数体非空、**每一条**指令都在支持面里，且内联比例过门槛。
///
/// 不做逐句回落 —— 那要把解释器的 `func` / `ip` / 帧状态搬进搬出，
/// 复杂度全花在胶水里，收益还是"解释器 + 一层壳"。
pub fn can_compile(unit: &Unit, idx: usize) -> bool {
    let Some(f) = unit.functions.get(idx) else {
        return false;
    };
    if f.code.is_empty() || !f.code.iter().all(|i| supported(i.op)) {
        return false;
    }
    let inline = f.code.iter().filter(|i| is_inline(i.op)).count();
    inline * 100 >= f.code.len() * INLINE_PCT
}

/// 这个函数在不在支持面里（不看内联比例），AOT 报告里用。
pub fn type_ok(unit: &Unit, idx: usize) -> bool {
    unit.functions
        .get(idx)
        .map(|f| !f.code.is_empty() && f.code.iter().all(|i| supported(i.op)))
        .unwrap_or(false)
}
