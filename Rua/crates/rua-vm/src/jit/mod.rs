//! baseline JIT（ADR-046）：把函数体交给 Cranelift 编成本机码。
//!
//! 定位：**不解类型**，只解"取指 + 分派"。热指令（`Move` / `LoadConst` /
//! 整数算术 / 整数比较 / 条件跳）在机器码里就地算完；其余落到 helper 上，
//! helper 里跑的就是解释器同一个 `arith` / `compare` / `call_*`，所以语义
//! 与解释器逐字一致 —— 差别只有"谁来走这条指令"。
//!
//! 为什么这一档值得做：直方图里 `Move 15.9% / Add 15.9% / LoadConst 15.7% /
//! JumpIfNot 10.0% / Lt 9.9% / Jump 8.9%` —— 前 7 条 84%。这些指令在解释器里
//! 每条都要"读 8 字节、查表、match、算下一跳"。
//!
//! 四条硬约束：
//! 1. **整函数编或整函数不编**。有一条不支持、或者内联比例不够（全走 helper
//!    会比解释器更慢），就整函数不编 —— 不做逐句回退，那要把解释器状态搬进
//!    搬出，得不偿失。
//! 2. **帧仍然由 Rust 这边管**。native 只碰 `stack[base + slot]`，不碰 `frames`；
//!    这样 GC 根集合、错误跨度、`unwind` 全都不用改。
//! 3. **`stack` 会 realloc**。所以 native 里不缓存 `Vec` 里的指针跨越 helper 调用，
//!    每个基本块开头重新取一次表头，`Call` 之后也重取。
//! 4. **槽位布局是编译期常量，不探测**。`Value` 的 `repr(C, u8)` 是契约
//!    （标签在偏移 0、载荷在偏移 8）。第一版按字节反推，读到了填充里的垃圾。

#[cfg(feature = "jit")]
use cranelift_codegen::settings::{self, Configurable};
#[cfg(feature = "jit")]
use cranelift_jit::{JITBuilder, JITModule};
#[cfg(feature = "jit")]
use cranelift_module::Linkage;

use rua_bytecode::builtin::Builtin;
use rua_bytecode::op::Op;
use rua_bytecode::unit::Unit;
use rua_core::error::{ErrorKind, RuaError};
use rua_core::span::{Span, SymbolId};
use rua_core::value::Value;

use crate::{Vm, decode_callee, host_index, is_host};

// 代码生成在 `rua-codegen`：同一份 `emit` 喂 `JITModule` 是 JIT，喂
// `ObjectModule` 是 AOT（ADR-047）。这个模块负责的是"谁来编、编完怎么接回
// 解释器"，不是"机器码长什么样"。

/// native 函数：`(vm, base, func) -> 状态`。状态 0 正常、1 抛出。
/// 生成函数的入口约定：`(vm, base, func, sp) -> 状态`。
///
/// 第 4 个参数 `sp` 是 `stack.as_ptr()`：调用方本来就拿着 `vm`，取一次地址几乎零成本，
/// 而被调方拿到它就不必在每次进入时再调一次 `rua_h_stack_ptr`。这也是"函数之间
/// 直接调用"的前置——那时被调方连 `vm` 里的栈都拿不到，只能靠参数传。
pub(crate) type Native = extern "C" fn(u64, u64, u64, u64) -> u64;

/// helper 统一签名：8 个 u64 进、1 个 u64 出。
///
/// 故意**做成统一形状**：cranelift 那边只声明一次签名，所有 helper 共用，
/// 少一处签名写错就是一整类段错误。用不上的参数填 0。
#[cfg(feature = "jit")]
type Helper = extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64) -> u64;

const OK: u64 = 0;
const THROWN: u64 = 1;

// ---------------------------------------------------------------------------
// helper：语义全在解释器里，这里只是"能被 C ABI 调到的门"
// ---------------------------------------------------------------------------

#[inline]
unsafe fn vm_of(p: u64) -> &'static mut Vm {
    unsafe { &mut *(p as *mut Vm) }
}

#[inline]
unsafe fn unit_of(vm: &Vm) -> &'static Unit {
    unsafe { &*vm.jit_unit }
}

/// 出错统一走这里：把 `RuaError` 收进 VM，交回一个状态码。
macro_rules! thrown {
    ($vm:expr, $e:expr) => {{
        $vm.jit_err = Some($e);
        return THROWN;
    }};
}

#[unsafe(export_name = "rua_h_stack_ptr")]
extern "C" fn h_stack_ptr(p: u64, _: u64, _: u64, _: u64, _: u64, _: u64, _: u64, _: u64) -> u64 {
    let vm = unsafe { vm_of(p) };
    vm.stack.as_ptr() as u64
}

/// 会 `ensure()` 的那几个 helper 的返回约定：**成功给新的栈基址，失败给 0**。
///
/// 以前它们返回状态码，生成端拿到状态码之后还要再调一次 `rua_h_stack_ptr`
/// 才能知道栈有没有被 realloc 挪走 —— 每次调用都多穿一道门。现在直接给地址：
/// 非 0 就是新的 `stack.as_ptr()`，0 表示出错（`vm.jit_err` 已经写好）。
///
/// 栈是 `Vec<Value>`，`as_ptr()` 不可能是 0，所以 0 这个哨兵不会误判。
macro_rules! okptr {
    ($vm:expr) => {
        $vm.stack.as_ptr() as u64
    };
}

macro_rules! thrown_ptr {
    ($vm:expr, $e:expr) => {{
        $vm.jit_err = Some($e);
        return 0;
    }};
}

/// 直接调用前的准备：GC 安全点 + 扩容 + 清被调方帧槽，**一次 Rust 门做完**。
///
/// 这三件事原来散在 `h_call -> jit_lookup -> jit_call` 里，一个都省不掉：
/// - 不跑 `gccheck` 就没有调用边界上的安全点；
/// - 不 `ensure` 被调方帧就写到 `Vec` 容量外面（`h_call` 一直替它做）；
/// - 不清帧槽，被调方读到的是上一次调用留下的值 —— 语义是"未初始化槽为 None"。
///
/// 参数：`p` = vm，`a` = `new_base`（被调方帧基址），`b` = `argc`（已由调用方写好的
/// 参数个数，这几个槽不能清），`c` = 被调方 `frame_slots`（编译期常量）。
/// 返回 `stack.as_ptr()`，0 表示出错。
///
/// 清槽从 `new_base + argc` 起：调用方摆参数时已经覆盖了前 `argc` 个槽。
#[unsafe(export_name = "rua_h_ensure")]
extern "C" fn h_ensure(p: u64, a: u64, b: u64, c: u64, _: u64, _: u64, _: u64, _: u64) -> u64 {
    let vm = unsafe { vm_of(p) };
    if vm.gc_pending {
        vm.collect();
    }
    let new_base = a as usize;
    let argc = b as usize;
    let slots = c as usize;
    vm.ensure(new_base + slots);
    for slot in (new_base + argc)..(new_base + slots) {
        vm.stack[slot] = Value::None;
    }
    okptr!(vm)
}

#[unsafe(export_name = "rua_h_gccheck")]
extern "C" fn h_gccheck(p: u64, _: u64, _: u64, _: u64, _: u64, _: u64, _: u64, _: u64) -> u64 {
    let vm = unsafe { vm_of(p) };
    if vm.gc_pending {
        vm.collect();
    }
    OK
}

/// `CheckType`：标注过返回类型的函数，出口都有一条。它要么过、要么抛，
/// 语义只在解释器那一份里，这里照旧转交。
///
/// 不把它当"编不了"是有教训的：它就是"`-> int` 的出口检查"，几乎每个带返回
/// 类型的函数末尾都有一条 —— 排掉它等于把绝大多数函数排在门外。
#[unsafe(export_name = "rua_h_check_type")]
extern "C" fn h_check_type(
    p: u64,
    base: u64,
    ip: u64,
    func: u64,
    a: u64,
    _: u64,
    _: u64,
    aux: u64,
) -> u64 {
    let vm = unsafe { vm_of(p) };
    let unit = unsafe { unit_of(vm) };
    let f = &unit.functions[func as usize];
    match vm.op_check_type((base + a) as usize, aux as u32, unit, f, ip as usize) {
        Ok(()) => OK,
        Err(e) => thrown!(vm, e),
    }
}

/// 机器码跑完一个函数时把"执行了多少条字节码"交回来一次。
///
/// 解释器是每条指令 `steps += 1`；JIT 里一指令一块，攒在栈槽里，
/// 出函数时一次结清 —— 否则 `steps` 会停在 0，bench 的吞吐与
/// 将来的指令预算全成摆设。
#[unsafe(export_name = "rua_h_steps")]
extern "C" fn h_steps(p: u64, n: u64, _: u64, _: u64, _: u64, _: u64, _: u64, _: u64) -> u64 {
    let vm = unsafe { vm_of(p) };
    vm.steps += n;
    OK
}

#[unsafe(export_name = "rua_h_move")]
extern "C" fn h_move(p: u64, base: u64, _: u64, _: u64, a: u64, b: u64, _: u64, _: u64) -> u64 {
    let vm = unsafe { vm_of(p) };
    vm.stack[(base + a) as usize] = vm.stack[(base + b) as usize].clone();
    OK
}

#[unsafe(export_name = "rua_h_const")]
extern "C" fn h_const(
    p: u64,
    base: u64,
    _: u64,
    func: u64,
    a: u64,
    _: u64,
    _: u64,
    aux: u64,
) -> u64 {
    let vm = unsafe { vm_of(p) };
    let unit = unsafe { unit_of(vm) };
    let f = &unit.functions[func as usize];
    match vm.const_value(f, aux as u32) {
        Ok(v) => {
            vm.stack[(base + a) as usize] = v;
            OK
        }
        Err(e) => thrown!(vm, e),
    }
}

#[unsafe(export_name = "rua_h_load_none")]
extern "C" fn h_load_none(
    p: u64,
    base: u64,
    _: u64,
    _: u64,
    a: u64,
    _: u64,
    _: u64,
    _: u64,
) -> u64 {
    let vm = unsafe { vm_of(p) };
    vm.stack[(base + a) as usize] = Value::None;
    OK
}

#[unsafe(export_name = "rua_h_load_bool")]
extern "C" fn h_load_bool(
    p: u64,
    base: u64,
    _: u64,
    _: u64,
    a: u64,
    b: u64,
    _: u64,
    _: u64,
) -> u64 {
    let vm = unsafe { vm_of(p) };
    vm.stack[(base + a) as usize] = Value::Bool(b != 0);
    OK
}

#[unsafe(export_name = "rua_h_arith")]
extern "C" fn h_arith(
    p: u64,
    base: u64,
    ip: u64,
    func: u64,
    a: u64,
    b: u64,
    c: u64,
    op: u64,
) -> u64 {
    let vm = unsafe { vm_of(p) };
    let unit = unsafe { unit_of(vm) };
    let f = &unit.functions[func as usize];
    let lhs = vm.stack[(base + b) as usize].clone();
    let rhs = vm.stack[(base + c) as usize].clone();
    let Some(op) = rua_bytecode::op::from_u8(op as u8) else {
        return THROWN;
    };
    let out = if matches!(op, Op::BitAnd | Op::BitOr | Op::BitXor | Op::Shl | Op::Shr) {
        vm.bitwise(op, &lhs, &rhs, f, ip as usize)
    } else {
        vm.arith(op, &lhs, &rhs, f, ip as usize)
    };
    match out {
        Ok(v) => {
            vm.stack[(base + a) as usize] = v;
            OK
        }
        Err(e) => thrown!(vm, e),
    }
}

#[unsafe(export_name = "rua_h_unary")]
extern "C" fn h_unary(
    p: u64,
    base: u64,
    ip: u64,
    func: u64,
    a: u64,
    b: u64,
    _: u64,
    op: u64,
) -> u64 {
    let vm = unsafe { vm_of(p) };
    let unit = unsafe { unit_of(vm) };
    let f = &unit.functions[func as usize];
    let src = vm.stack[(base + b) as usize].clone();
    let v = match rua_bytecode::op::from_u8(op as u8) {
        Some(Op::Not) => match src {
            Value::Bool(x) => Value::Bool(!x),
            _ => thrown!(
                vm,
                vm.err(f, ip as usize, ErrorKind::TypeMismatch, "`!` needs a bool")
            ),
        },
        _ => match src {
            Value::Int(i) => match i.checked_neg() {
                Some(n) => Value::Int(n),
                None => thrown!(
                    vm,
                    vm.err(
                        f,
                        ip as usize,
                        ErrorKind::Overflow,
                        format!("`-({i})` is outside the 64-bit integer range")
                    )
                ),
            },
            Value::Float(fv) => Value::Float(-fv),
            _ => thrown!(
                vm,
                vm.err(f, ip as usize, ErrorKind::TypeMismatch, "unary `-` needs a number")
            ),
        },
    };
    vm.stack[(base + a) as usize] = v;
    OK
}

#[unsafe(export_name = "rua_h_compare")]
extern "C" fn h_compare(
    p: u64,
    base: u64,
    ip: u64,
    func: u64,
    a: u64,
    b: u64,
    c: u64,
    op: u64,
) -> u64 {
    let vm = unsafe { vm_of(p) };
    let unit = unsafe { unit_of(vm) };
    let f = &unit.functions[func as usize];
    let lhs = vm.stack[(base + b) as usize].clone();
    let rhs = vm.stack[(base + c) as usize].clone();
    let Some(op) = rua_bytecode::op::from_u8(op as u8) else {
        return THROWN;
    };
    match vm.compare(op, &lhs, &rhs, f, ip as usize) {
        Ok(v) => {
            vm.stack[(base + a) as usize] = Value::Bool(v);
            OK
        }
        Err(e) => thrown!(vm, e),
    }
}

/// 返回 0 = 不跳、1 = 跳、2 = 抛出。
#[unsafe(export_name = "rua_h_jumpif")]
extern "C" fn h_jumpif(
    p: u64,
    base: u64,
    ip: u64,
    func: u64,
    a: u64,
    _: u64,
    _: u64,
    _: u64,
) -> u64 {
    let vm = unsafe { vm_of(p) };
    let unit = unsafe { unit_of(vm) };
    let f = &unit.functions[func as usize];
    match vm.stack[(base + a) as usize] {
        Value::Bool(x) => {
            if x {
                1
            } else {
                0
            }
        }
        _ => {
            let e = vm.err(
                f,
                ip as usize,
                ErrorKind::TypeMismatch,
                "a branch condition must be bool (Rua has no truthiness)",
            );
            vm.jit_err = Some(e);
            2
        }
    }
}

/// 返回：把结果写进**调用方的结果槽**，不是 `vm.jit_ret`（ADR-063）。
///
/// 结果槽就是 `base - 1` —— 这不是巧合，是帧布局：调用方那句 `Call a` 让
/// 被调方帧从 `frame_base + a + 1` 开始，所以 `base - 1` 正是它的结果槽。
///
/// 为什么不能再用 `jit_ret`：走了 `h_call` 时，Rust 侧 `jit_call` 会读 `jit_ret`
/// 再写回槽里；而生成码直接调用没有那个 Rust 侧了，值必须在被调方自己手里落地，
/// 否则调用方拿到的是槽里的旧值。
#[unsafe(export_name = "rua_h_ret")]
extern "C" fn h_ret(p: u64, base: u64, _: u64, _: u64, a: u64, _: u64, _: u64, _: u64) -> u64 {
    let vm = unsafe { vm_of(p) };
    let v = vm.stack[(base + a) as usize].clone();
    // `base == 0` 只有一种情况：`Vm::call` 的顶层入口（帧从槽 0 开始，脚底下
    // 没有结果槽可用）。那一层仍旧走 `jit_ret`；其余所有帧都写 `base - 1`。
    if base > 0 {
        vm.stack[(base - 1) as usize] = v;
    } else {
        vm.jit_ret = v;
    }
    OK
}

#[unsafe(export_name = "rua_h_ret_none")]
extern "C" fn h_ret_none(p: u64, base: u64, _: u64, _: u64, _: u64, _: u64, _: u64, _: u64) -> u64 {
    let vm = unsafe { vm_of(p) };
    if base > 0 {
        vm.stack[(base - 1) as usize] = Value::None;
    } else {
        vm.jit_ret = Value::None;
    }
    OK
}

#[unsafe(export_name = "rua_h_call")]
extern "C" fn h_call(
    p: u64,
    base: u64,
    ip: u64,
    func: u64,
    a: u64,
    argc: u64,
    _: u64,
    aux: u64,
) -> u64 {
    let vm = unsafe { vm_of(p) };
    // 调用是安全点：`gc_pending` 在这里处理掉，生成端就不用先单独调一次
    // `rua_h_gccheck`（每次调用省一道 Rust 门，保证一样）。
    if vm.gc_pending {
        vm.collect();
    }
    let unit = unsafe { unit_of(vm) };
    let f = &unit.functions[func as usize];
    let frame_base = base as usize;
    let aux = aux as u32;
    let (is_builtin, idx) = decode_callee(aux);

    if is_host(aux) {
        match vm.call_host(
            unit,
            host_index(aux),
            frame_base + a as usize + 1,
            argc as usize,
            f,
            ip as usize,
        ) {
            Ok(v) => {
                vm.stack[frame_base + a as usize] = v;
                return okptr!(vm);
            }
            Err(e) => thrown_ptr!(vm, e),
        }
    }
    if is_builtin {
        let Some(bi) = Builtin::from_index(idx) else {
            let e = vm.err(f, ip as usize, ErrorKind::HostError, "unknown builtin index");
            thrown_ptr!(vm, e)
        };
        match vm.call_builtin(
            unit,
            bi,
            frame_base + a as usize + 1,
            argc as usize,
            f,
            ip as usize,
        ) {
            Ok(v) => {
                vm.stack[frame_base + a as usize] = v;
                return okptr!(vm);
            }
            Err(e) => thrown_ptr!(vm, e),
        }
    }

    match vm.call_rua_direct_or_interpret(unit, idx as usize, frame_base, a as usize, argc as usize)
    {
        Some(v) => {
            vm.stack[frame_base + a as usize] = v;
            okptr!(vm)
        }
        // 错误已经在 `jit_err` 里了，返回 0 让生成码往错误块走。
        None => 0,
    }
}

#[unsafe(export_name = "rua_h_call_dyn")]
extern "C" fn h_call_dyn(
    p: u64,
    base: u64,
    ip: u64,
    func: u64,
    a: u64,
    b: u64,
    c: u64,
    _: u64,
) -> u64 {
    let vm = unsafe { vm_of(p) };
    // 同上：安全点收进 helper。
    if vm.gc_pending {
        vm.collect();
    }
    let unit = unsafe { unit_of(vm) };
    let mut f = std::sync::Arc::clone(&unit.functions[func as usize]);
    let mut ipv = ip as usize;
    let floor = vm.frames.len();
    match vm.op_call_dyn(
        unit,
        (base + a) as usize,
        b as usize,
        (base + c) as usize,
        &mut f,
        &mut ipv,
    ) {
        // 外部函数指针（ADR-070）走这条：没压帧，结果已经写回 `base + a`。
        Ok(false) => return okptr!(vm),
        Ok(true) => {}
        Err(e) => thrown_ptr!(vm, e),
    }
    // `op_call_dyn` 只做"解析被调值 + 压帧 + 改 `func`/`ip`"——解释器那边靠主循环
    // 接着跑，机器码这边没有主循环，**必须自己把这一帧跑到底**。
    //
    // 跑法照抄 `call_rua_direct_or_interpret`：把 `nest_floor` 抬到这一帧之前，
    // 它 return 时 `unwind` 就停在边界、把值直接交回来（边界上不写 `ret_slot`，
    // 所以这里自己写）。
    let prev = vm.nest_floor;
    vm.nest_floor = floor;
    let out = vm.execute(unit, 0);
    vm.nest_floor = prev;
    match out {
        Ok(crate::Stop::Return(v)) => {
            vm.stack[(base + a) as usize] = v;
            okptr!(vm)
        }
        // 机器码调到的那一帧没有协程可挂：`await` 在 JIT 路径上不许挂起。
        Ok(crate::Stop::Suspend) => thrown_ptr!(
            vm,
            rua_core::RuaError::new(
                rua_core::ErrorKind::HostError,
                "`await` cannot suspend inside a JIT frame (this path has no coroutine)",
                rua_core::Span::empty(),
            )
        ),
        Err(e) => thrown_ptr!(vm, e),
    }
}

// ---------------------------------------------------------------------------
// 容器 / 对象 / 字符串：语义全在 `Vm::op_*`，这里只是"能被 C ABI 调到的门"
// ---------------------------------------------------------------------------

#[unsafe(export_name = "rua_h_new_array")]
extern "C" fn h_new_array(
    p: u64,
    base: u64,
    _: u64,
    _: u64,
    a: u64,
    cap: u64,
    _: u64,
    _: u64,
) -> u64 {
    let vm = unsafe { vm_of(p) };
    vm.op_new_array((base + a) as usize, cap as usize);
    OK
}

#[unsafe(export_name = "rua_h_array_push")]
extern "C" fn h_array_push(
    p: u64,
    base: u64,
    ip: u64,
    func: u64,
    a: u64,
    b: u64,
    _: u64,
    _: u64,
) -> u64 {
    let vm = unsafe { vm_of(p) };
    let unit = unsafe { unit_of(vm) };
    let f = &unit.functions[func as usize];
    match vm.op_array_push((base + a) as usize, (base + b) as usize, f, ip as usize) {
        Ok(()) => OK,
        Err(e) => thrown!(vm, e),
    }
}

#[unsafe(export_name = "rua_h_array_len")]
extern "C" fn h_array_len(
    p: u64,
    base: u64,
    ip: u64,
    func: u64,
    a: u64,
    b: u64,
    _: u64,
    _: u64,
) -> u64 {
    let vm = unsafe { vm_of(p) };
    let unit = unsafe { unit_of(vm) };
    let f = &unit.functions[func as usize];
    match vm.op_array_len((base + a) as usize, (base + b) as usize, f, ip as usize) {
        Ok(()) => OK,
        Err(e) => thrown!(vm, e),
    }
}

#[unsafe(export_name = "rua_h_array_get")]
extern "C" fn h_array_get(
    p: u64,
    base: u64,
    ip: u64,
    func: u64,
    a: u64,
    b: u64,
    c: u64,
    _: u64,
) -> u64 {
    let vm = unsafe { vm_of(p) };
    let unit = unsafe { unit_of(vm) };
    let f = &unit.functions[func as usize];
    match vm.op_array_get(
        (base + a) as usize,
        (base + b) as usize,
        (base + c) as usize,
        f,
        ip as usize,
    ) {
        Ok(()) => OK,
        Err(e) => thrown!(vm, e),
    }
}

#[unsafe(export_name = "rua_h_array_set")]
extern "C" fn h_array_set(
    p: u64,
    base: u64,
    ip: u64,
    func: u64,
    a: u64,
    b: u64,
    c: u64,
    _: u64,
) -> u64 {
    let vm = unsafe { vm_of(p) };
    let unit = unsafe { unit_of(vm) };
    let f = &unit.functions[func as usize];
    match vm.op_array_set(
        (base + a) as usize,
        (base + b) as usize,
        (base + c) as usize,
        f,
        ip as usize,
    ) {
        Ok(()) => OK,
        Err(e) => thrown!(vm, e),
    }
}

#[unsafe(export_name = "rua_h_new_dict")]
extern "C" fn h_new_dict(
    p: u64,
    base: u64,
    _: u64,
    _: u64,
    a: u64,
    cap: u64,
    _: u64,
    _: u64,
) -> u64 {
    let vm = unsafe { vm_of(p) };
    vm.op_new_dict((base + a) as usize, cap as usize);
    OK
}

#[unsafe(export_name = "rua_h_dict_len")]
extern "C" fn h_dict_len(
    p: u64,
    base: u64,
    ip: u64,
    func: u64,
    a: u64,
    b: u64,
    _: u64,
    _: u64,
) -> u64 {
    let vm = unsafe { vm_of(p) };
    let unit = unsafe { unit_of(vm) };
    let f = &unit.functions[func as usize];
    match vm.op_dict_len((base + a) as usize, (base + b) as usize, f, ip as usize) {
        Ok(()) => OK,
        Err(e) => thrown!(vm, e),
    }
}

#[unsafe(export_name = "rua_h_dict_get")]
extern "C" fn h_dict_get(
    p: u64,
    base: u64,
    ip: u64,
    func: u64,
    a: u64,
    b: u64,
    c: u64,
    _: u64,
) -> u64 {
    let vm = unsafe { vm_of(p) };
    let unit = unsafe { unit_of(vm) };
    let f = &unit.functions[func as usize];
    match vm.op_dict_get(
        (base + a) as usize,
        (base + b) as usize,
        (base + c) as usize,
        f,
        ip as usize,
    ) {
        Ok(()) => OK,
        Err(e) => thrown!(vm, e),
    }
}

#[unsafe(export_name = "rua_h_dict_set")]
extern "C" fn h_dict_set(
    p: u64,
    base: u64,
    ip: u64,
    func: u64,
    a: u64,
    b: u64,
    c: u64,
    _: u64,
) -> u64 {
    let vm = unsafe { vm_of(p) };
    let unit = unsafe { unit_of(vm) };
    let f = &unit.functions[func as usize];
    match vm.op_dict_set(
        (base + a) as usize,
        (base + b) as usize,
        (base + c) as usize,
        f,
        ip as usize,
    ) {
        Ok(()) => OK,
        Err(e) => thrown!(vm, e),
    }
}

#[unsafe(export_name = "rua_h_dict_entry")]
extern "C" fn h_dict_entry(
    p: u64,
    base: u64,
    ip: u64,
    func: u64,
    a: u64,
    b: u64,
    c: u64,
    aux: u64,
) -> u64 {
    let vm = unsafe { vm_of(p) };
    let unit = unsafe { unit_of(vm) };
    let f = &unit.functions[func as usize];
    match vm.op_dict_entry(
        (base + a) as usize,
        (base + b) as usize,
        (base + c) as usize,
        aux as u32,
        f,
        ip as usize,
    ) {
        Ok(()) => OK,
        Err(e) => thrown!(vm, e),
    }
}

#[unsafe(export_name = "rua_h_new_object")]
extern "C" fn h_new_object(
    p: u64,
    base: u64,
    ip: u64,
    func: u64,
    a: u64,
    _: u64,
    _: u64,
    aux: u64,
) -> u64 {
    let vm = unsafe { vm_of(p) };
    let unit = unsafe { unit_of(vm) };
    let f = &unit.functions[func as usize];
    match vm.op_new_object(unit, (base + a) as usize, aux as u32, f, ip as usize) {
        Ok(()) => OK,
        Err(e) => thrown!(vm, e),
    }
}

#[unsafe(export_name = "rua_h_new_column")]
extern "C" fn h_new_column(
    p: u64,
    base: u64,
    ip: u64,
    func: u64,
    a: u64,
    _: u64,
    _: u64,
    aux: u64,
) -> u64 {
    let vm = unsafe { vm_of(p) };
    let unit = unsafe { unit_of(vm) };
    let f = &unit.functions[func as usize];
    match vm.op_new_column(unit, (base + a) as usize, aux as u32, f, ip as usize) {
        Ok(()) => OK,
        Err(e) => thrown!(vm, e),
    }
}

#[unsafe(export_name = "rua_h_init_field")]
extern "C" fn h_init_field(
    p: u64,
    base: u64,
    ip: u64,
    func: u64,
    a: u64,
    b: u64,
    _: u64,
    aux: u64,
) -> u64 {
    let vm = unsafe { vm_of(p) };
    let unit = unsafe { unit_of(vm) };
    let f = &unit.functions[func as usize];
    match vm.op_init_field(
        unit,
        (base + a) as usize,
        (base + b) as usize,
        aux as u32,
        f,
        ip as usize,
    ) {
        Ok(()) => OK,
        Err(e) => thrown!(vm, e),
    }
}

#[unsafe(export_name = "rua_h_get_field")]
extern "C" fn h_get_field(
    p: u64,
    base: u64,
    ip: u64,
    func: u64,
    a: u64,
    b: u64,
    _: u64,
    aux: u64,
) -> u64 {
    let vm = unsafe { vm_of(p) };
    let unit = unsafe { unit_of(vm) };
    let f = &unit.functions[func as usize];
    match vm.op_get_field(
        unit,
        (base + a) as usize,
        (base + b) as usize,
        aux as u32,
        f,
        ip as usize,
    ) {
        Ok(()) => OK,
        Err(e) => thrown!(vm, e),
    }
}

#[unsafe(export_name = "rua_h_load_field")]
extern "C" fn h_load_field(
    p: u64,
    base: u64,
    ip: u64,
    func: u64,
    a: u64,
    b: u64,
    c: u64,
    aux: u64,
) -> u64 {
    let vm = unsafe { vm_of(p) };
    let unit = unsafe { unit_of(vm) };
    let f = &unit.functions[func as usize];
    match vm.op_load_field(
        unit,
        (base + a) as usize,
        (base + b) as usize,
        c as usize,
        aux as u32,
        f,
        ip as usize,
    ) {
        Ok(()) => OK,
        Err(e) => thrown!(vm, e),
    }
}

#[unsafe(export_name = "rua_h_store_field")]
extern "C" fn h_store_field(
    p: u64,
    base: u64,
    ip: u64,
    func: u64,
    a: u64,
    b: u64,
    c: u64,
    aux: u64,
) -> u64 {
    let vm = unsafe { vm_of(p) };
    let unit = unsafe { unit_of(vm) };
    let f = &unit.functions[func as usize];
    match vm.op_store_field(
        unit,
        (base + a) as usize,
        (base + b) as usize,
        c as usize,
        aux as u32,
        f,
        ip as usize,
    ) {
        Ok(()) => OK,
        Err(e) => thrown!(vm, e),
    }
}

#[unsafe(export_name = "rua_h_set_field")]
extern "C" fn h_set_field(
    p: u64,
    base: u64,
    ip: u64,
    func: u64,
    a: u64,
    b: u64,
    _: u64,
    aux: u64,
) -> u64 {
    let vm = unsafe { vm_of(p) };
    let unit = unsafe { unit_of(vm) };
    let f = &unit.functions[func as usize];
    match vm.op_set_field(
        unit,
        (base + a) as usize,
        (base + b) as usize,
        aux as u32,
        f,
        ip as usize,
    ) {
        Ok(()) => OK,
        Err(e) => thrown!(vm, e),
    }
}

#[unsafe(export_name = "rua_h_to_string")]
extern "C" fn h_to_string(
    p: u64,
    base: u64,
    _: u64,
    _: u64,
    a: u64,
    b: u64,
    _: u64,
    _: u64,
) -> u64 {
    let vm = unsafe { vm_of(p) };
    let unit = unsafe { unit_of(vm) };
    vm.op_to_string(unit, (base + a) as usize, (base + b) as usize);
    OK
}

#[unsafe(export_name = "rua_h_to_int")]
extern "C" fn h_to_int(
    p: u64,
    base: u64,
    ip: u64,
    func: u64,
    a: u64,
    b: u64,
    _: u64,
    _: u64,
) -> u64 {
    let vm = unsafe { vm_of(p) };
    let unit = unsafe { unit_of(vm) };
    let f = &unit.functions[func as usize];
    match vm.to_int((base + b) as usize, f, ip as usize) {
        Ok(v) => {
            vm.stack[(base + a) as usize] = v;
            OK
        }
        Err(e) => thrown!(vm, e),
    }
}

#[unsafe(export_name = "rua_h_to_float")]
extern "C" fn h_to_float(
    p: u64,
    base: u64,
    ip: u64,
    func: u64,
    a: u64,
    b: u64,
    _: u64,
    _: u64,
) -> u64 {
    let vm = unsafe { vm_of(p) };
    let unit = unsafe { unit_of(vm) };
    let f = &unit.functions[func as usize];
    match vm.to_float((base + b) as usize, f, ip as usize) {
        Ok(v) => {
            vm.stack[(base + a) as usize] = v;
            OK
        }
        Err(e) => thrown!(vm, e),
    }
}

#[unsafe(export_name = "rua_h_is_type")]
extern "C" fn h_is_type(
    p: u64,
    base: u64,
    _: u64,
    _: u64,
    a: u64,
    b: u64,
    _: u64,
    aux: u64,
) -> u64 {
    let vm = unsafe { vm_of(p) };
    vm.op_is_type((base + a) as usize, (base + b) as usize, aux as u32);
    OK
}

#[unsafe(export_name = "rua_h_check_not_none")]
extern "C" fn h_check_not_none(
    p: u64,
    base: u64,
    ip: u64,
    func: u64,
    a: u64,
    _: u64,
    _: u64,
    _: u64,
) -> u64 {
    let vm = unsafe { vm_of(p) };
    let unit = unsafe { unit_of(vm) };
    let f = &unit.functions[func as usize];
    match vm.op_check_not_none((base + a) as usize, f, ip as usize) {
        Ok(()) => OK,
        Err(e) => thrown!(vm, e),
    }
}

#[unsafe(export_name = "rua_h_concat_n")]
extern "C" fn h_concat_n(p: u64, base: u64, _: u64, _: u64, a: u64, b: u64, c: u64, _: u64) -> u64 {
    let vm = unsafe { vm_of(p) };
    let unit = unsafe { unit_of(vm) };
    vm.op_concat_n(unit, (base + a) as usize, (base + b) as usize, c as usize);
    OK
}

#[unsafe(export_name = "rua_h_panic")]
extern "C" fn h_panic(
    p: u64,
    base: u64,
    ip: u64,
    func: u64,
    a: u64,
    _: u64,
    _: u64,
    _: u64,
) -> u64 {
    let vm = unsafe { vm_of(p) };
    let unit = unsafe { unit_of(vm) };
    let f = &unit.functions[func as usize];
    let e = vm.op_panic((base + a) as usize, f, ip as usize);
    thrown!(vm, e)
}

/// `CallMethodDyn`：内建接收者就地算，对象走"解析 + 直调/解释"。
#[unsafe(export_name = "rua_h_call_method")]
extern "C" fn h_call_method(
    p: u64,
    base: u64,
    ip: u64,
    func: u64,
    a: u64,
    argc: u64,
    _: u64,
    aux: u64,
) -> u64 {
    let vm = unsafe { vm_of(p) };
    // 同上：安全点收进 helper。
    if vm.gc_pending {
        vm.collect();
    }
    let unit = unsafe { unit_of(vm) };
    let f = &unit.functions[func as usize];
    let frame_base = base as usize;
    let av = (base + a) as usize;
    let name = SymbolId(aux as u32);

    if let Some(v) = vm.method_fast(unit, frame_base, av, argc as usize, name, f, ip as usize) {
        return match v {
            Ok(v) => {
                vm.stack[av] = v;
                okptr!(vm)
            }
            Err(e) => thrown_ptr!(vm, e),
        };
    }
    let idx = match vm.resolve_method(unit, av, argc as usize, name, f, ip as usize) {
        Ok(i) => i,
        Err(e) => thrown_ptr!(vm, e),
    };
    match vm.call_rua_direct_or_interpret(unit, idx, frame_base, a as usize, argc as usize) {
        Some(v) => {
            vm.stack[av] = v;
            okptr!(vm)
        }
        None => 0,
    }
}

/// `?`：0 = 继续、2 = 已把返回值放进 `jit_ret`（调用方立刻 ret）。
#[unsafe(export_name = "rua_h_try_propagate")]
extern "C" fn h_try_propagate(
    p: u64,
    base: u64,
    ip: u64,
    func: u64,
    a: u64,
    b: u64,
    _: u64,
    _: u64,
) -> u64 {
    let vm = unsafe { vm_of(p) };
    let unit = unsafe { unit_of(vm) };
    let mut f = std::sync::Arc::clone(&unit.functions[func as usize]);
    let mut ipv = ip as usize;
    match vm.try_propagate(
        unit,
        (base + a) as usize,
        (base + b) as usize,
        &mut f,
        &mut ipv,
    ) {
        Ok(None) => OK,
        Ok(Some(v)) => {
            // 同 `h_ret`：结果落进调用方的结果槽（`base - 1`），`base == 0` 的
            // 顶层入口仍走 `jit_ret`。
            if base > 0 {
                vm.stack[(base - 1) as usize] = v;
            } else {
                vm.jit_ret = v;
            }
            2
        }
        Err(e) => thrown!(vm, e),
    }
}

/// 所有 helper 的注册表。名字必须和 IR 里声明的一字不差。
#[cfg(feature = "jit")]
const HELPERS: &[(&str, Helper)] = &[
    ("rua_h_stack_ptr", h_stack_ptr),
    ("rua_h_gccheck", h_gccheck),
    ("rua_h_steps", h_steps),
    ("rua_h_check_type", h_check_type),
    ("rua_h_move", h_move),
    ("rua_h_const", h_const),
    ("rua_h_load_none", h_load_none),
    ("rua_h_load_bool", h_load_bool),
    ("rua_h_arith", h_arith),
    ("rua_h_unary", h_unary),
    ("rua_h_compare", h_compare),
    ("rua_h_jumpif", h_jumpif),
    ("rua_h_ret", h_ret),
    ("rua_h_ret_none", h_ret_none),
    ("rua_h_call", h_call),
    ("rua_h_call_dyn", h_call_dyn),
    ("rua_h_new_array", h_new_array),
    ("rua_h_array_push", h_array_push),
    ("rua_h_array_len", h_array_len),
    ("rua_h_array_get", h_array_get),
    ("rua_h_array_set", h_array_set),
    ("rua_h_new_dict", h_new_dict),
    ("rua_h_dict_len", h_dict_len),
    ("rua_h_dict_get", h_dict_get),
    ("rua_h_dict_set", h_dict_set),
    ("rua_h_dict_entry", h_dict_entry),
    ("rua_h_new_object", h_new_object),
    ("rua_h_new_column", h_new_column),
    ("rua_h_init_field", h_init_field),
    ("rua_h_get_field", h_get_field),
    ("rua_h_load_field", h_load_field),
    ("rua_h_store_field", h_store_field),
    ("rua_h_set_field", h_set_field),
    ("rua_h_to_string", h_to_string),
    ("rua_h_to_int", h_to_int),
    ("rua_h_to_float", h_to_float),
    ("rua_h_is_type", h_is_type),
    ("rua_h_check_not_none", h_check_not_none),
    ("rua_h_concat_n", h_concat_n),
    ("rua_h_panic", h_panic),
    ("rua_h_call_method", h_call_method),
    ("rua_h_try_propagate", h_try_propagate),
    ("rua_h_ensure", h_ensure),
];

// ---------------------------------------------------------------------------
// 支持面
// ---------------------------------------------------------------------------

/// 支持面、内联比例、`can_compile` 全在 `rua-codegen`：JIT 与 AOT 用的是
/// **同一份判据**。放在这一层转发，是为了让 `rua_supported_op` 这个公开名字
/// 不变（`--profile` 与实际编不编要能对上）。
#[cfg(feature = "jit")]
pub fn supported(op: Op) -> bool {
    rua_codegen::supported(op)
}

// ---------------------------------------------------------------------------
// Jit：模块 + 已编函数表 + 热度计数
// ---------------------------------------------------------------------------
/// 调用多少次之后才编。一次性脚本编了纯亏，所以得有点热度。
#[cfg(feature = "jit")]
const HOT: u32 = 16;

#[cfg(feature = "jit")]
pub(crate) struct Jit {
    module: JITModule,
    /// 按**函数下标**直接寻址，不用哈希表。
    ///
    /// 解释器每个 `Call` 都要问一次"这个函数编过没"，而函数下标本来就稠密 ——
    /// 一次哈希在这里是纯浪费。`04_fib` 那种递归基准每秒问几十万次，
    /// 差的就是这几次内存访问。
    fns: Vec<Option<Native>>,
    counts: Vec<u16>,
    refused: Vec<bool>,
    /// 已编函数数。0 的时候 `jit_lookup` 连表都不用看。
    n_compiled: usize,
    enabled: bool,
}

#[cfg(feature = "jit")]
impl Jit {
    /// 建不起来（ISA 不认、设置非法）就返回 `None`，上层当"没开 JIT"。
    pub(crate) fn new(enabled: bool) -> Option<Self> {
        let mut flag = settings::builder();
        // 产物就在本进程里跑，不要 PIC，省一层 GOT。
        flag.set("is_pic", "false").ok()?;
        // 基线档也要让它做寄存器分配与基本块合并：一指令一块的形状下，
        // `none` 会让每条指令都从栈槽重读，白丢一半收益。
        flag.set("opt_level", "speed").ok()?;
        let isa = cranelift_native::builder()
            .ok()?
            .finish(settings::Flags::new(flag))
            .ok()?;
        let mut builder = JITBuilder::with_isa(isa, cranelift_module::default_libcall_names());
        for (name, f) in HELPERS {
            builder.symbol(*name, *f as *const u8);
        }
        Some(Jit {
            module: JITModule::new(builder),
            fns: Vec::new(),
            counts: Vec::new(),
            refused: Vec::new(),
            n_compiled: 0,
            enabled,
        })
    }

    fn grow(&mut self, idx: usize) {
        if self.fns.len() <= idx {
            self.fns.resize(idx + 1, None);
            self.counts.resize(idx + 1, 0);
            self.refused.resize(idx + 1, false);
        }
    }

    #[inline]
    pub(crate) fn compiled(&self, idx: usize) -> Option<Native> {
        self.fns.get(idx).copied().flatten()
    }

    /// 记一次调用；到阈值就编。
    pub(crate) fn note_call(&mut self, unit: &Unit, idx: usize) {
        if !self.enabled {
            return;
        }
        self.grow(idx);
        if self.fns[idx].is_some() || self.refused[idx] {
            return;
        }
        self.counts[idx] = self.counts[idx].saturating_add(1);
        if self.counts[idx] < HOT as u16 {
            return;
        }
        self.try_compile(unit, idx);
    }

    /// 编一次（不判热度）。
    pub(crate) fn try_compile(&mut self, unit: &Unit, idx: usize) -> bool {
        self.grow(idx);
        if self.fns[idx].is_some() {
            return true;
        }
        if self.refused[idx] {
            return false;
        }
        if !rua_codegen::can_compile(unit, idx) {
            self.refused[idx] = true;
            return false;
        }
        // 判据与代码生成都在 `rua-codegen`；这里只负责"什么时候编、编完记哪儿"。
        let name = format!("rua_jit_{idx}");
        // `direct = false`：JIT 是逐函数 `JITModule` + `Linkage::Local`，既没有
        // "谁编了"的构建期全知，也没有稳定符号可跨函数引用（ADR-063）。
        let fid = match rua_codegen::emit(&mut self.module, unit, idx, Linkage::Local, &name, false) {
            Ok(f) => f,
            Err(_) => {
                self.refused[idx] = true;
                return false;
            }
        };
        if self.module.finalize_definitions().is_err() {
            self.refused[idx] = true;
            return false;
        }
        // SAFETY：`fid` 刚 finalize 出来，签名就是 `emit` 里声明的那一个。
        let f: Native = unsafe { std::mem::transmute(self.module.get_finalized_function(fid)) };
        self.fns[idx] = Some(f);
        self.n_compiled += 1;
        true
    }

    pub(crate) fn stats(&self) -> (usize, usize) {
        (self.n_compiled, self.refused.iter().filter(|r| **r).count())
    }
}

impl Vm {
    /// 装一张**已经编好的**函数表（AOT 产物用，ADR-047）。
    ///
    /// `table` 指向 AOT 产物里的 `rua_aot_table`：第 0 项是函数个数，之后每项
    /// 是该函数下标的入口地址，`0` 表示"这个函数没编、走解释器"。
    ///
    /// # Safety
    ///
    /// `table` 必须是链接进本进程的 `rua_aot_table` 首地址，且里面的每个非零
    /// 地址都满足 `(vm, base, func) -> u64` 的 C 约定、并且是**同一个镜像**
    /// 编出来的（槽位布局与函数下标都要对得上）。传别的指针就是未定义行为。
    #[cfg(feature = "aot")]
    pub unsafe fn install_natives(&mut self, table: *const usize) {
        let n = unsafe { *table };
        let mut fns = Vec::with_capacity(n);
        for i in 0..n {
            let p = unsafe { *table.add(1 + i) };
            // SAFETY：按 `table` 的契约，非零项就是函数入口。
            fns.push(if p == 0 {
                None
            } else {
                Some(unsafe { std::mem::transmute::<usize, Native>(p) })
            });
        }
        self.n_natives = fns.iter().filter(|f| f.is_some()).count();
        self.natives = fns;
    }

    /// 装进来的 native 函数个数（AOT 产物用；JIT 走 `jit_stats`）。
    #[cfg(feature = "aot")]
    pub fn native_count(&self) -> usize {
        self.n_natives
    }

    /// 查一次表：这个函数编过没有。没编过（无论 AOT 还是 JIT）都是 `None`。
    ///
    /// 解释器每个 `Call` 都要问一次，所以它必须是"两次比较 + 一次数组读"。
    /// AOT 的入口表放在前面查：它装上之后就不再变，命中率高且省掉 `Option<Jit>`
    /// 的那一层解引用。
    #[inline]
    pub(crate) fn jit_lookup(&self, idx: usize) -> Option<Native> {
        if self.n_natives != 0 {
            if let Some(Some(f)) = self.natives.get(idx) {
                return Some(*f);
            }
        }
        #[cfg(feature = "jit")]
        {
            let j = self.jit.as_ref()?;
            if j.n_compiled == 0 {
                return None;
            }
            j.compiled(idx)
        }
        #[cfg(not(feature = "jit"))]
        None
    }

    /// 直调一个已编好的函数。
    ///
    /// 帧仍然由 Rust 这边开：`new_base` 之后的槽先清成 `None`，native 只读写
    /// `stack[new_base + slot]`。这样 GC 根集合与 `unwind` 一行都不用改。
    /// 直调一个已编好的函数。**错误不走返回值**，一律就地写进 `jit_err`。
    ///
    /// 为什么不用 `Result<Value, RuaError>`：`RuaError` 带 `String` + `Span` +
    /// `Vec<Frame>`，整个 `Result` 是 80 字节，走隐藏指针返回。而这条链有四层
    /// （`jit_call → jit_invoke → call_rua_direct_or_interpret → h_call`），
    /// 一层一层按值搬 80 字节、写完再读出来再写。换成 `Option<Value>` 是 24 字节，
    /// 而且只有真出错时才构造那个大的 `RuaError`。
    pub(crate) fn jit_call(
        &mut self,
        unit: &Unit,
        native: Native,
        idx: usize,
        new_base: usize,
        argc: usize,
    ) -> Option<Value> {
        let Some(callee) = unit.functions.get(idx) else {
            self.jit_err = Some(RuaError::new(
                ErrorKind::Arity,
                "the call target is not in the function table",
                Span::empty(),
            ));
            return None;
        };
        self.ensure(new_base + callee.frame_slots as usize);
        for slot in (new_base + argc)..(new_base + callee.frame_slots as usize) {
            self.stack[slot] = Value::None;
        }
        self.jit_unit = unit as *const Unit;
        self.jit_ret = Value::None;
        self.jit_err = None;
        // 生成函数的入口/出口约定（ADR-063）：**返回当前的栈根指针，0 表示出错**
        // （返回值走 `jit_ret`）。之所以返回指针而不是状态码：`ensure()` 扩容能让
        // `Vec<Value>` 搬家，调用方手里那个 `sp` 会变成野指针，而"返回值必须被
        // 消费才能算出值栈基址"这件事能在编译期逼着每一处调用刷新。
        let sp = native(
            self as *mut Vm as u64,
            new_base as u64,
            idx as u64,
            self.stack.as_ptr() as u64,
        );
        if sp == 0 {
            if self.jit_err.is_none() {
                self.jit_err = Some(RuaError::new(
                    ErrorKind::HostError,
                    "JIT threw but produced no error",
                    Span::empty(),
                ));
            }
            return None;
        }
        // 结果在被调方自己手里落进 `stack[new_base - 1]`（就是调用方的结果槽），
        // 这里只取值 —— 不再经过 `jit_ret` 这个中转字段（ADR-063）。
        // `new_base == 0` 是 `Vm::call` 的顶层入口，脚底下没有结果槽，走 `jit_ret`。
        if new_base == 0 {
            Some(self.jit_ret.clone())
        } else {
            Some(self.stack[new_base - 1].clone())
        }
    }

    /// 编过的函数直接调；没编过的走解释器。
    ///
    /// 返回 `None` 表示"这个函数没编"；`Some(None)` 表示编过但出错了（错误在
    /// `jit_err` 里）；`Some(Some(v))` 才是正常值。
    ///
    /// `h_call` 走这条：native 里再 `Call` 一个 Rua 函数时，被调方可能编过
    /// （那就直调），也可能没编（那就压帧跑解释器）——由这里决定。
    pub(crate) fn jit_invoke(
        &mut self,
        unit: &Unit,
        idx: usize,
        new_base: usize,
        argc: usize,
    ) -> Option<Option<Value>> {
        let native = self.jit_lookup(idx)?;
        Some(self.jit_call(unit, native, idx, new_base, argc))
    }

    /// `Call` 的落地：能直调就直调，否则压帧跑解释器。
    ///
    /// 这是 native 与解释器之间的**唯一**交界：compiled 的被调方不进
    /// `frames`（它不碰帧），没编过的才压帧。两边都返回 `Option<Value>`，
    /// 出错时把 `RuaError` 放进 `jit_err`（不再按值层层搬运）。
    pub(crate) fn call_rua_direct_or_interpret(
        &mut self,
        unit: &Unit,
        idx: usize,
        frame_base: usize,
        a: usize,
        argc: usize,
    ) -> Option<Value> {
        let new_base = frame_base + a + 1;
        self.jit_unit = unit as *const Unit;

        if let Some(r) = self.jit_invoke(unit, idx, new_base, argc) {
            return r;
        }

        let Some(callee) = unit.functions.get(idx) else {
            self.jit_err = Some(RuaError::new(
                ErrorKind::Arity,
                "the call target is not in the function table",
                Span::empty(),
            ));
            return None;
        };
        self.ensure(new_base + callee.frame_slots as usize);
        for slot in (new_base + argc)..(new_base + callee.frame_slots as usize) {
            self.stack[slot] = Value::None;
        }
        let floor = self.frames.len();
        self.frames.push(crate::Frame {
            func: idx,
            base: new_base as u32,
            ret_ip: 0,
            ret_slot: (frame_base + a) as u32,
        });
        let prev = self.nest_floor;
        self.nest_floor = floor;
        let out = self.execute(unit, 0);
        self.nest_floor = prev;
        while self.frames.len() > floor {
            self.frames.pop();
        }
        match out {
            Ok(crate::Stop::Return(v)) => Some(v),
            // 这条路径同样没有协程可挂（机器码调进来的帧）。
            Ok(crate::Stop::Suspend) => {
                self.jit_err = Some(rua_core::RuaError::new(
                    rua_core::ErrorKind::HostError,
                    "`await` cannot suspend inside a JIT frame (this path has no coroutine)",
                    rua_core::Span::empty(),
                ));
                None
            }
            Err(e) => {
                self.jit_err = Some(e);
                None
            }
        }
    }
}
