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

use cranelift_codegen::settings::{self, Configurable};
use cranelift_jit::{JITBuilder, JITModule};

use rua_bytecode::builtin::Builtin;
use rua_bytecode::op::Op;
use rua_bytecode::unit::Unit;
use rua_core::error::{ErrorKind, RuaError};
use rua_core::span::Span;
use rua_core::value::Value;

use crate::{decode_callee, host_index, is_host, Vm};

mod emit;
use emit::emit;

/// native 函数：`(vm, base, func) -> 状态`。状态 0 正常、1 抛出。
pub(crate) type Native = extern "C" fn(u64, u64, u64) -> u64;

/// helper 统一签名：8 个 u64 进、1 个 u64 出。
///
/// 故意**做成统一形状**：cranelift 那边只声明一次签名，所有 helper 共用，
/// 少一处签名写错就是一整类段错误。用不上的参数填 0。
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

extern "C" fn h_stack_ptr(p: u64, _: u64, _: u64, _: u64, _: u64, _: u64, _: u64, _: u64) -> u64 {
    let vm = unsafe { vm_of(p) };
    vm.stack.as_ptr() as u64
}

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
extern "C" fn h_steps(p: u64, n: u64, _: u64, _: u64, _: u64, _: u64, _: u64, _: u64) -> u64 {
    let vm = unsafe { vm_of(p) };
    vm.steps += n;
    OK
}

extern "C" fn h_move(p: u64, base: u64, _: u64, _: u64, a: u64, b: u64, _: u64, _: u64) -> u64 {
    let vm = unsafe { vm_of(p) };
    vm.stack[(base + a) as usize] = vm.stack[(base + b) as usize].clone();
    OK
}

extern "C" fn h_const(p: u64, base: u64, _: u64, func: u64, a: u64, _: u64, _: u64, aux: u64) -> u64 {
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

extern "C" fn h_load_none(p: u64, base: u64, _: u64, _: u64, a: u64, _: u64, _: u64, _: u64) -> u64 {
    let vm = unsafe { vm_of(p) };
    vm.stack[(base + a) as usize] = Value::None;
    OK
}

extern "C" fn h_load_bool(p: u64, base: u64, _: u64, _: u64, a: u64, b: u64, _: u64, _: u64) -> u64 {
    let vm = unsafe { vm_of(p) };
    vm.stack[(base + a) as usize] = Value::Bool(b != 0);
    OK
}

extern "C" fn h_arith(p: u64, base: u64, ip: u64, func: u64, a: u64, b: u64, c: u64, op: u64) -> u64 {
    let vm = unsafe { vm_of(p) };
    let unit = unsafe { unit_of(vm) };
    let f = &unit.functions[func as usize];
    let lhs = vm.stack[(base + b) as usize].clone();
    let rhs = vm.stack[(base + c) as usize].clone();
    let Some(op) = rua_bytecode::op::from_u8(op as u8) else {
        return THROWN;
    };
    let out = if matches!(
        op,
        Op::BitAnd | Op::BitOr | Op::BitXor | Op::Shl | Op::Shr
    ) {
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

extern "C" fn h_unary(p: u64, base: u64, ip: u64, func: u64, a: u64, b: u64, _: u64, op: u64) -> u64 {
    let vm = unsafe { vm_of(p) };
    let unit = unsafe { unit_of(vm) };
    let f = &unit.functions[func as usize];
    let src = vm.stack[(base + b) as usize].clone();
    let v = match rua_bytecode::op::from_u8(op as u8) {
        Some(Op::Not) => match src {
            Value::Bool(x) => Value::Bool(!x),
            _ => thrown!(
                vm,
                vm.err(f, ip as usize, ErrorKind::TypeMismatch, "`!` 需要 bool")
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
                        format!("`-({i})` 超出 64 位整数范围")
                    )
                ),
            },
            Value::Float(fv) => Value::Float(-fv),
            _ => thrown!(
                vm,
                vm.err(
                    f,
                    ip as usize,
                    ErrorKind::TypeMismatch,
                    "一元 `-` 需要数字"
                )
            ),
        },
    };
    vm.stack[(base + a) as usize] = v;
    OK
}

extern "C" fn h_compare(p: u64, base: u64, ip: u64, func: u64, a: u64, b: u64, c: u64, op: u64) -> u64 {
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
extern "C" fn h_jumpif(p: u64, base: u64, ip: u64, func: u64, a: u64, _: u64, _: u64, _: u64) -> u64 {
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
                "分支条件必须是 bool（Rua 没有 truthiness）",
            );
            vm.jit_err = Some(e);
            2
        }
    }
}

extern "C" fn h_ret(p: u64, base: u64, _: u64, _: u64, a: u64, _: u64, _: u64, _: u64) -> u64 {
    let vm = unsafe { vm_of(p) };
    vm.jit_ret = vm.stack[(base + a) as usize].clone();
    OK
}

extern "C" fn h_ret_none(p: u64, _: u64, _: u64, _: u64, _: u64, _: u64, _: u64, _: u64) -> u64 {
    let vm = unsafe { vm_of(p) };
    vm.jit_ret = Value::None;
    OK
}

extern "C" fn h_call(p: u64, base: u64, ip: u64, func: u64, a: u64, argc: u64, _: u64, aux: u64) -> u64 {
    let vm = unsafe { vm_of(p) };
    let unit = unsafe { unit_of(vm) };
    let f = &unit.functions[func as usize];
    let frame_base = base as usize;
    let aux = aux as u32;
    let (is_builtin, idx) = decode_callee(aux);

    if is_host(aux) {
        match vm.call_host(unit, host_index(aux), frame_base + a as usize + 1, argc as usize, f, ip as usize) {
            Ok(v) => {
                vm.stack[frame_base + a as usize] = v;
                return OK;
            }
            Err(e) => thrown!(vm, e),
        }
    }
    if is_builtin {
        let Some(bi) = Builtin::from_index(idx) else {
            let e = vm.err(f, ip as usize, ErrorKind::HostError, "未知的内建函数编号");
            thrown!(vm, e)
        };
        match vm.call_builtin(unit, bi, frame_base + a as usize + 1, argc as usize, f, ip as usize) {
            Ok(v) => {
                vm.stack[frame_base + a as usize] = v;
                return OK;
            }
            Err(e) => thrown!(vm, e),
        }
    }

    match vm.call_rua_direct_or_interpret(unit, idx as usize, frame_base, a as usize, argc as usize) {
        Ok(v) => {
            vm.stack[frame_base + a as usize] = v;
            OK
        }
        Err(e) => thrown!(vm, e),
    }
}

extern "C" fn h_call_dyn(p: u64, base: u64, ip: u64, func: u64, a: u64, b: u64, c: u64, _: u64) -> u64 {
    let vm = unsafe { vm_of(p) };
    let unit = unsafe { unit_of(vm) };
    let mut f = std::sync::Arc::clone(&unit.functions[func as usize]);
    let mut ipv = ip as usize;
    match vm.op_call_dyn(unit, (base + a) as usize, b as usize, (base + c) as usize, &mut f, &mut ipv) {
        Ok(()) => OK,
        Err(e) => thrown!(vm, e),
    }
}

/// 所有 helper 的注册表。名字必须和 IR 里声明的一字不差。
const HELPERS: &[(&str, Helper)] = &[
    ("h_stack_ptr", h_stack_ptr),
    ("h_gccheck", h_gccheck),
    ("h_steps", h_steps),
    ("h_check_type", h_check_type),
    ("h_move", h_move),
    ("h_const", h_const),
    ("h_load_none", h_load_none),
    ("h_load_bool", h_load_bool),
    ("h_arith", h_arith),
    ("h_unary", h_unary),
    ("h_compare", h_compare),
    ("h_jumpif", h_jumpif),
    ("h_ret", h_ret),
    ("h_ret_none", h_ret_none),
    ("h_call", h_call),
    ("h_call_dyn", h_call_dyn),
];

// ---------------------------------------------------------------------------
// 支持面
// ---------------------------------------------------------------------------

/// 这条指令能不能编。
///
/// 判据不是"难不难"，而是"**能不能只用 helper 表达、不碰 frames**"。
/// 数组 / 对象 / 字典 / 闭包 / 类型检查 / 字符串拼接一律不进第一版：它们的
/// arm 里要读 `unit` 的 descriptor、要推帧、要抛带跨度的错，收益却不在热路径上。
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

// ---------------------------------------------------------------------------
// Jit：模块 + 已编函数表 + 热度计数
// ---------------------------------------------------------------------------

/// 调用多少次之后才编。一次性脚本编了纯亏，所以得有点热度。
const HOT: u32 = 16;

/// 编进来值不值：只有"大部分指令能在机器码里就地算完"的函数才编。
///
/// 全走 helper 的函数编了**更慢** —— 每条指令多一次调用，还要多付一次入口
/// 的栈指针重取。实测（ADR-046 §4）：`04_fib` 那种函数体几乎全是调用的，
/// 编了只有解释器的 0.83 倍。这一档的承诺是"不劣化"，所以先算账再编。
const INLINE_PCT: usize = 55;

/// 这些指令不调 helper，直接在块内展开。
fn is_inline(op: Op) -> bool {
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

/// 能不能编：函数体非空、**每一条**指令都在支持面里，且内联比例过门槛。
///
/// 不做逐句回落 —— 那要把解释器的 `func` / `ip` / 帧状态搬进搬出，
/// 复杂度全花在胶水上，收益还是"解释器 + 一层壳"。
fn can_compile(unit: &Unit, idx: usize) -> bool {
    let Some(f) = unit.functions.get(idx) else {
        return false;
    };
    if f.code.is_empty() || !f.code.iter().all(|i| supported(i.op)) {
        return false;
    }
    let inline = f.code.iter().filter(|i| is_inline(i.op)).count();
    inline * 100 >= f.code.len() * INLINE_PCT
}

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
        if !can_compile(unit, idx) {
            self.refused[idx] = true;
            return false;
        }
        match emit(&mut self.module, unit, idx) {
            Ok(p) => {
                // SAFETY：`p` 刚 finalize 出来，签名就是上面声明的那一个。
                let f: Native = unsafe { std::mem::transmute(p) };
                self.fns[idx] = Some(f);
                self.n_compiled += 1;
                true
            }
            Err(_) => {
                self.refused[idx] = true;
                false
            }
        }
    }

    pub(crate) fn stats(&self) -> (usize, usize) {
        (self.n_compiled, self.refused.iter().filter(|r| **r).count())
    }
}

impl Vm {
    /// 查一次表：这个函数编过没有。没开 JIT 或没编过都是 `None`。
    ///
    /// 解释器每个 `Call` 都要问一次，所以它必须是"两次比较 + 一次数组读"。
    #[inline]
    pub(crate) fn jit_lookup(&self, idx: usize) -> Option<Native> {
        let j = self.jit.as_ref()?;
        if j.n_compiled == 0 {
            return None;
        }
        j.compiled(idx)
    }

    /// 直调一个已编好的函数。
    ///
    /// 帧仍然由 Rust 这边开：`new_base` 之后的槽先清成 `None`，native 只读写
    /// `stack[new_base + slot]`。这样 GC 根集合与 `unwind` 一行都不用改。
    pub(crate) fn jit_call(
        &mut self,
        unit: &Unit,
        native: Native,
        idx: usize,
        new_base: usize,
        argc: usize,
    ) -> Result<Value, RuaError> {
        let Some(callee) = unit.functions.get(idx) else {
            return Err(RuaError::new(
                ErrorKind::Arity,
                "调用目标不在函数表里",
                Span::empty(),
            ));
        };
        self.ensure(new_base + callee.frame_slots as usize);
        for slot in (new_base + argc)..(new_base + callee.frame_slots as usize) {
            self.stack[slot] = Value::None;
        }
        self.jit_unit = unit as *const Unit;
        self.jit_ret = Value::None;
        self.jit_err = None;
        let status = native(self as *mut Vm as u64, new_base as u64, idx as u64);
        if status != OK {
            let e = self.jit_err.take().unwrap_or_else(|| {
                RuaError::new(ErrorKind::HostError, "JIT 抛出但没有错误", Span::empty())
            });
            return Err(e);
        }
        Ok(self.jit_ret.clone())
    }

    /// 编过的函数直接调；没编过的走解释器。返回 `None` 表示"这个函数没编"。
    ///
    /// `h_call` 走这条：native 里再 `Call` 一个 Rua 函数时，被调方可能编过
    /// （那就直调），也可能没编（那就压帧跑解释器）——由这里决定。
    pub(crate) fn jit_invoke(
        &mut self,
        unit: &Unit,
        idx: usize,
        new_base: usize,
        argc: usize,
    ) -> Option<Result<Value, RuaError>> {
        let native = self.jit_lookup(idx)?;
        Some(self.jit_call(unit, native, idx, new_base, argc))
    }

    /// `Call` 的落地：能直调就直调，否则压帧跑解释器。
    ///
    /// 这是 native 与解释器之间的**唯一**交界：compiled 的被调方不进
    /// `frames`（它不碰帧），没编过的才压帧。两边返回的都是 `Result<Value>`，
    /// 调用点不知道中间跨过去了哪一侧。
    pub(crate) fn call_rua_direct_or_interpret(
        &mut self,
        unit: &Unit,
        idx: usize,
        frame_base: usize,
        a: usize,
        argc: usize,
    ) -> Result<Value, RuaError> {
        let new_base = frame_base + a + 1;
        self.jit_unit = unit as *const Unit;

        if let Some(r) = self.jit_invoke(unit, idx, new_base, argc) {
            return r;
        }

        let Some(callee) = unit.functions.get(idx) else {
            return Err(RuaError::new(
                ErrorKind::Arity,
                "调用目标不在函数表里",
                Span::empty(),
            ));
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
        let out = self.execute(unit);
        self.nest_floor = prev;
        while self.frames.len() > floor {
            self.frames.pop();
        }
        out
    }
}