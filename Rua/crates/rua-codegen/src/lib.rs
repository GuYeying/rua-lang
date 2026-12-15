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
// 直接调用的记账
// ---------------------------------------------------------------------------

/// 统计"会发成直接调用"和"只能退回 `h_call`"的调用点，`rua-aot stats` 用。
///
/// 记这个数不是为了好看：直接调用是**构建期静态判断**，某个函数一旦掉出支持面，
/// 调用它的地方会**静默退回 `h_call`** —— 行为对、速度回退、没有任何提示。
/// 所以这两个数字要能随时看到。
///
/// 判据与 `emit` 里那段必须一致：脚本函数 + 参数个数正好对上 + 被调方在支持面里。
pub fn count_call_sites(unit: &Unit) -> (usize, usize) {
    use rua_bytecode::builtin::{decode_callee, is_host};
    let (mut direct, mut fallback) = (0, 0);
    for idx in 0..unit.functions.len() {
        // 编不出来的函数根本不发码，里面的调用点也就无所谓了。
        if !can_compile(unit, idx) {
            continue;
        }
        for i in &unit.functions[idx].code {
            if i.op != Op::Call {
                continue;
            }
            let aux = i.aux;
            if decode_callee(aux).0 || is_host(aux) {
                continue; // builtin / host: no generated code to call directly
            }
            let t = aux as usize;
            let ok = unit
                .functions
                .get(t)
                .is_some_and(|cf| cf.params == i.b as u8 && can_compile(unit, t));
            if ok {
                direct += 1;
            } else {
                fallback += 1;
            }
        }
    }
    (direct, fallback)
}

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
    "rua_h_new_array",
    "rua_h_array_push",
    "rua_h_array_len",
    "rua_h_array_get",
    "rua_h_array_set",
    "rua_h_new_dict",
    "rua_h_dict_len",
    "rua_h_dict_get",
    "rua_h_dict_set",
    "rua_h_dict_entry",
    "rua_h_new_object",
    "rua_h_new_column",
    "rua_h_init_field",
    "rua_h_get_field",
    "rua_h_load_field",
    "rua_h_store_field",
    "rua_h_set_field",
    "rua_h_to_string",
    "rua_h_to_int",
    "rua_h_to_float",
    "rua_h_is_type",
    "rua_h_check_not_none",
    "rua_h_concat_n",
    "rua_h_panic",
    "rua_h_call_method",
    "rua_h_try_propagate",
    "rua_h_ensure",
];

// ---------------------------------------------------------------------------
// 支持面
// ---------------------------------------------------------------------------

/// 这条指令能不能编。
///
/// 判据不是"难不难"，而是"**能不能只用 helper 表达、不碰 frames**"。
/// 容器 / 对象 / 字符串都符合这条：语义抽在 `Vm::op_*` 里，helper 只是门。
/// 唯一真有帧问题的是对象方法调用 —— 它走 `resolve_method` + 直调，和 `Call`
/// 同一条路。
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
            | Op::CallMethodDyn
            | Op::CheckType
            | Op::CheckNotNone
            | Op::IsType
            | Op::ToInt
            | Op::ToFloat
            | Op::ToString
            | Op::Return
            | Op::ReturnNone
            | Op::TryPropagate
            | Op::NewObject
            | Op::InitField
            | Op::GetFieldDyn
            | Op::LoadField
            | Op::StoreField
            | Op::SetFieldDyn
            | Op::NewArray
            | Op::ArrayGet
            | Op::ArraySet
            | Op::ArrayPush
            | Op::ArrayLen
            | Op::NewDict
            | Op::DictGet
            | Op::DictSet
            | Op::DictLen
            | Op::DictEntry
            | Op::NewColumn
            | Op::ConcatN
            | Op::Panic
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
