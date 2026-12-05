//! 一个函数的机器码生成。
//!
//! 形状：**每条字节码一条 Cranelift 基本块**，块尾跳下一块。热指令（`Move` /
//! `LoadConst` / 整数算术 / 整数比较 / 条件跳）在块内直接展开成机器码；其余
//! 调 helper —— helper 里跑的就是解释器那份 `arith` / `compare` / `call_*`，
//! 所以语义不分叉（ADR-046）。
//!
//! 槽位布局**不探测**：`Value` 是 `repr(C, u8)`（`rua-core::value`），标签字节
//! 在偏移 0、载荷在偏移 8、槽宽 16，这三条是编译期常量。第一版按字节反推布局，
//! 读到了标签后面那 7 字节填充（不确定值），release 下推出错位、debug 下恰好
//! 撞上"两种标签一样"而静默关掉 JIT —— 测试"通过"、机器码一条没跑。

use std::collections::HashMap;

use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::{
    AbiParam, FuncRef, InstBuilder, MemFlags, StackSlotData, StackSlotKind, Value as Clv, types,
};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_module::{FuncId, Linkage, Module};

use rua_bytecode::op::Op;
use rua_bytecode::pool::Const;
use rua_bytecode::unit::Unit;
use rua_core::value::{Kind, Value};

use crate::HELPERS;

/// 标签字节里放的就是 `Kind` 的编号 —— 与 `value.rs` 的判别编号是同一套。
const TAG_BOOL: i64 = Kind::Bool as i64;
const TAG_INT: i64 = Kind::Int as i64;
const TAG_FLOAT: i64 = Kind::Float as i64;

/// `Value` 的尺寸与两个偏移（`repr(C, u8)` 契约）。
const SLOT: i64 = Value::SLOT_SIZE as i64;
const OFF_TAG: i64 = Value::TAG_OFFSET as i64;
const OFF_PAY: i64 = Value::PAYLOAD_OFFSET as i64;

/// 编一个函数，把机器码写进 `module`，返回它的 `FuncId`。
///
/// **后端无关**：JIT 传 `JITModule` + `Linkage::Local`，AOT 传 `ObjectModule` +
/// `Linkage::Export`（ADR-047）。`finalize` 与"取入口地址"是调用方的事 ——
/// 那是两种后端唯一不能共用的两行。
#[allow(unused_assignments)]
pub fn emit<M: Module>(
    module: &mut M,
    unit: &Unit,
    idx: usize,
    linkage: Linkage,
    name: &str,
) -> Result<FuncId, String> {
    let f = &unit.functions[idx];
    let n = f.code.len();

    // `(vm, base, func) -> 状态`
    let mut sig = module.make_signature();
    for _ in 0..3 {
        sig.params.push(AbiParam::new(types::I64));
    }
    sig.returns.push(AbiParam::new(types::I64));

    let fid = module
        .declare_function(name, linkage, &sig)
        .map_err(|e| e.to_string())?;

    let mut ctx = module.make_context();
    ctx.func.signature = sig.clone();

    // helper 统一形状：8 进 1 出。
    let mut hsig = module.make_signature();
    for _ in 0..8 {
        hsig.params.push(AbiParam::new(types::I64));
    }
    hsig.returns.push(AbiParam::new(types::I64));

    let mut fb_ctx = FunctionBuilderContext::new();
    {
        let mut b = FunctionBuilder::new(&mut ctx.func, &mut fb_ctx);

        let mut hrefs: HashMap<&'static str, FuncRef> = HashMap::new();
        for name in HELPERS {
            let hid = module
                .declare_function(name, Linkage::Import, &hsig)
                .map_err(|e| e.to_string())?;
            let fr = module.declare_func_in_func(hid, b.func);
            hrefs.insert(name, fr);
        }

        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        let p = b.block_params(entry)[0];
        let base = b.block_params(entry)[1];
        let funcarg = b.block_params(entry)[2];

        // 执行过的字节码条数。放栈槽而不是块参数：每条边都去改块参数不值当，
        // 而"一指令一块"意味着它每块都要 +1。
        let cnt = b.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, 8, 3));
        let zero = b.ins().iconst(types::I64, 0);
        b.ins().stack_store(zero, cnt, 0);

        let mut blocks = Vec::with_capacity(n);
        for _ in 0..n {
            blocks.push(b.create_block());
        }
        // 跳出函数体末尾 / 跳到非法目标时落到这里：按"返回 None"处理。
        let tail = b.create_block();
        // helper 报错：状态 1 交回 VM，由它把 `jit_err` 取出来抛。
        let err = b.create_block();

        let flags = MemFlags::new();

        macro_rules! iconst {
            ($v:expr) => {
                b.ins().iconst(types::I64, $v)
            };
        }

        /// `sp + (base + slot) * 16 + off`
        macro_rules! addr {
            ($sp:expr, $slot:expr, $off:expr) => {{
                let s = b.ins().iadd_imm(base, $slot);
                let o = b.ins().imul_imm(s, SLOT);
                let q = b.ins().iadd($sp, o);
                b.ins().iadd_imm(q, $off)
            }};
        }

        macro_rules! tag_of {
            ($sp:expr, $slot:expr) => {{
                let at = addr!($sp, $slot, OFF_TAG);
                let t8 = b.ins().load(types::I8, flags, at, 0);
                b.ins().uextend(types::I64, t8)
            }};
        }

        macro_rules! pay_of {
            ($sp:expr, $slot:expr) => {{
                let ap = addr!($sp, $slot, OFF_PAY);
                b.ins().load(types::I64, flags, ap, 0)
            }};
        }

        /// 清 16 字节 → 写标签字节 →（可选）写载荷。
        ///
        /// 先清零是为了不把上一帧的 `GcRef` 留在"标签说 Int"的槽里：
        /// GC 只看标签，不会误扫，但调试输出会骗人。
        macro_rules! put {
            ($sp:expr, $slot:expr, $tag:expr, $pay:expr) => {{
                let a0 = addr!($sp, $slot, 0);
                let z = iconst!(0i64);
                b.ins().store(flags, z, a0, 0);
                b.ins().store(flags, z, a0, 8);
                let at = addr!($sp, $slot, OFF_TAG);
                let t = $tag;
                let t8 = b.ins().ireduce(types::I8, t);
                b.ins().store(flags, t8, at, 0);
                if let Some(pv) = $pay {
                    let ap = addr!($sp, $slot, OFF_PAY);
                    b.ins().store(flags, pv, ap, 0);
                }
            }};
        }

        /// 浮点版本：标签写 `Float`，载荷按 `f64` 存。与 `put!` 同一套清零顺序，
        /// 只是载荷不是 I64 而是 F64 —— 存宽度由值的类型决定。
        macro_rules! put_f64 {
            ($sp:expr, $slot:expr, $val:expr) => {{
                let a0 = addr!($sp, $slot, 0);
                let z = iconst!(0i64);
                b.ins().store(flags, z, a0, 0);
                b.ins().store(flags, z, a0, 8);
                let at = addr!($sp, $slot, OFF_TAG);
                let tf = iconst!(TAG_FLOAT);
                let t8 = b.ins().ireduce(types::I8, tf);
                b.ins().store(flags, t8, at, 0);
                let ap = addr!($sp, $slot, OFF_PAY);
                b.ins().store(flags, $val, ap, 0);
            }};
        }
        let mut sp: Option<Clv> = None;
        macro_rules! sp {
            () => {{
                let s = match sp {
                    Some(v) => v,
                    None => {
                        let fr = hrefs["rua_h_stack_ptr"];
                        let call = b
                            .ins()
                            .call(fr, &[p, base, base, funcarg, base, base, base, base]);
                        let v = b.inst_results(call)[0];
                        sp = Some(v);
                        v
                    }
                };
                s
            }};
        }

        macro_rules! hcall {
            ($name:literal, $ip:expr, $a:expr, $bb:expr, $c:expr, $aux:expr) => {{
                let ipv = iconst!($ip);
                let av = iconst!($a);
                let bv = iconst!($bb);
                let cv = iconst!($c);
                let auxv = iconst!($aux);
                let fr = hrefs[$name];
                let call = b.ins().call(fr, &[p, base, ipv, funcarg, av, bv, cv, auxv]);
                sp = None;
                b.inst_results(call)[0]
            }};
        }

        macro_rules! check {
            ($st:expr, $next:expr) => {{
                let bad = b.ins().icmp_imm(IntCC::NotEqual, $st, 0);
                b.ins().brif(bad, err, &[], $next, &[]);
            }};
        }

        /// 把累计条数交给 VM。函数一次调用只有一次，摊到每条指令上可以忽略。
        macro_rules! flush_steps {
            () => {{
                let c = b.ins().stack_load(types::I64, cnt, 0);
                let fr = hrefs["rua_h_steps"];
                let call = b.ins().call(fr, &[p, c, c, c, c, c, c, c]);
                let _ = b.inst_results(call);
            }};
        }

        b.ins().jump(blocks[0], &[]);

        for (ip, instr) in f.code.iter().enumerate() {
            b.switch_to_block(blocks[ip]);
            sp = None;
            // 进块即计数：抛错的指令也算执行过，与解释器 `steps += 1` 对齐。
            let c = b.ins().stack_load(types::I64, cnt, 0);
            let c = b.ins().iadd_imm(c, 1);
            b.ins().stack_store(c, cnt, 0);

            let next = if ip + 1 < n { blocks[ip + 1] } else { tail };
            let ip_after = (ip + 1) as i64;
            let a = instr.a as i64;
            let bb = instr.b as i64;
            let cslot = instr.c as i64;
            let aux = instr.aux as i64;

            /// 跳转目标落地成块；越界（跳到代码末尾或负数）落到 `tail`。
            macro_rules! target_block {
                ($rel:expr) => {{
                    let t = ip_after + $rel as i64;
                    if t >= 0 && (t as usize) < n {
                        blocks[t as usize]
                    } else {
                        tail
                    }
                }};
            }

            match instr.op {
                Op::Nop => {
                    b.ins().jump(next, &[]);
                }
                // 安全点不能跳：跳过它等于让 `gc_pending` 永远没人处理。
                Op::GcCheck => {
                    let _ = hcall!("rua_h_gccheck", ip_after, 0, 0, 0, 0);
                    b.ins().jump(next, &[]);
                }

                Op::Move => {
                    let s = sp!();
                    let sa = addr!(s, bb, 0);
                    let da = addr!(s, a, 0);
                    let lo = b.ins().load(types::I64, flags, sa, 0);
                    let hi = b.ins().load(types::I64, flags, sa, 8);
                    b.ins().store(flags, lo, da, 0);
                    b.ins().store(flags, hi, da, 8);
                    b.ins().jump(next, &[]);
                }

                Op::LoadConst => match f.consts.at(instr.aux) {
                    // 常量池里是什么编的时候就知道了 —— 直接展开。
                    Const::Int(v) => {
                        let s = sp!();
                        let pv = iconst!(v);
                        put!(s, a, iconst!(TAG_INT), Some(pv));
                        b.ins().jump(next, &[]);
                    }
                    Const::Bool(v) => {
                        let s = sp!();
                        let pv = iconst!(if v { 1i64 } else { 0i64 });
                        put!(s, a, iconst!(TAG_BOOL), Some(pv));
                        b.ins().jump(next, &[]);
                    }
                    // `Str` / `Func` / `Type` 与 `None` 都交给 helper：
                    // 前三种要读池子与 intern，最后一种走同一扇门也不会慢。
                    _ => {
                        let st = hcall!("rua_h_const", ip_after, a, 0, 0, aux);
                        check!(st, next);
                    }
                },

                Op::LoadNone => {
                    let st = hcall!("rua_h_load_none", ip_after, a, 0, 0, 0);
                    check!(st, next);
                }
                Op::LoadBool => {
                    let st = hcall!("rua_h_load_bool", ip_after, a, bb, 0, 0);
                    check!(st, next);
                }

                Op::Add | Op::Sub | Op::Mul => {
                    // 两条快路径：int 配 int、float 配 float 都在机器码里算。
                    // 溢出或类型不配对回 helper —— 那里抛的是与解释器一字不差的那条错。
                    let s = sp!();
                    let tb = tag_of!(s, bb);
                    let tc = tag_of!(s, cslot);
                    let i1 = b.ins().icmp_imm(IntCC::Equal, tb, TAG_INT);
                    let i2 = b.ins().icmp_imm(IntCC::Equal, tc, TAG_INT);
                    let both_int = b.ins().band(i1, i2);
                    let int_blk = b.create_block();
                    let probe = b.create_block();
                    let slow = b.create_block();
                    b.ins().brif(both_int, int_blk, &[], probe, &[]);

                    // int：溢出就落 `slow`，由 helper 抛"超出 64 位整数范围"。
                    b.switch_to_block(int_blk);
                    let x = pay_of!(s, bb);
                    let y = pay_of!(s, cslot);
                    let (res, of) = match instr.op {
                        Op::Add => b.ins().sadd_overflow(x, y),
                        Op::Sub => b.ins().ssub_overflow(x, y),
                        _ => b.ins().smul_overflow(x, y),
                    };
                    let done = b.create_block();
                    b.ins().brif(of, slow, &[], done, &[]);
                    b.switch_to_block(done);
                    put!(s, a, iconst!(TAG_INT), Some(res));
                    b.ins().jump(next, &[]);

                    // float：载荷本来就是 f64，直接算。不做类型提升 —— `1 + 1.5`
                    // 在解释器里是 Number 的混合运算，走 helper。
                    b.switch_to_block(probe);
                    let f1 = b.ins().icmp_imm(IntCC::Equal, tb, TAG_FLOAT);
                    let f2 = b.ins().icmp_imm(IntCC::Equal, tc, TAG_FLOAT);
                    let both_f = b.ins().band(f1, f2);
                    let f_blk = b.create_block();
                    b.ins().brif(both_f, f_blk, &[], slow, &[]);
                    b.switch_to_block(f_blk);
                    let ap1 = addr!(s, bb, OFF_PAY);
                    let ap2 = addr!(s, cslot, OFF_PAY);
                    let fx = b.ins().load(types::F64, flags, ap1, 0);
                    let fy = b.ins().load(types::F64, flags, ap2, 0);
                    let fz = match instr.op {
                        Op::Add => b.ins().fadd(fx, fy),
                        Op::Sub => b.ins().fsub(fx, fy),
                        _ => b.ins().fmul(fx, fy),
                    };
                    put_f64!(s, a, fz);
                    b.ins().jump(next, &[]);

                    b.switch_to_block(slow);
                    sp = None;
                    let st = hcall!("rua_h_arith", ip_after, a, bb, cslot, instr.op as i64);
                    check!(st, next);
                }

                Op::Lt | Op::Le | Op::Gt | Op::Ge | Op::Eq | Op::Ne => {
                    let s = sp!();
                    let tb = tag_of!(s, bb);
                    let tc = tag_of!(s, cslot);
                    let i1 = b.ins().icmp_imm(IntCC::Equal, tb, TAG_INT);
                    let i2 = b.ins().icmp_imm(IntCC::Equal, tc, TAG_INT);
                    let both_int = b.ins().band(i1, i2);
                    let int_blk = b.create_block();
                    let probe = b.create_block();
                    let slow = b.create_block();
                    b.ins().brif(both_int, int_blk, &[], probe, &[]);

                    b.switch_to_block(int_blk);
                    let x = pay_of!(s, bb);
                    let y = pay_of!(s, cslot);
                    let cc = match instr.op {
                        Op::Lt => IntCC::SignedLessThan,
                        Op::Le => IntCC::SignedLessThanOrEqual,
                        Op::Gt => IntCC::SignedGreaterThan,
                        Op::Ge => IntCC::SignedGreaterThanOrEqual,
                        Op::Eq => IntCC::Equal,
                        _ => IntCC::NotEqual,
                    };
                    let bit = b.ins().icmp(cc, x, y);
                    let pv = b.ins().uextend(types::I64, bit);
                    put!(s, a, iconst!(TAG_BOOL), Some(pv));
                    b.ins().jump(next, &[]);

                    // float 比：`fcmp` 的 IEEE 语义与解释器里那一次 `f64` 比较一致
                    // （`NaN` 比什么都不等、`-0.0 == 0.0`）。
                    b.switch_to_block(probe);
                    let f1 = b.ins().icmp_imm(IntCC::Equal, tb, TAG_FLOAT);
                    let f2 = b.ins().icmp_imm(IntCC::Equal, tc, TAG_FLOAT);
                    let both_f = b.ins().band(f1, f2);
                    let f_blk = b.create_block();
                    b.ins().brif(both_f, f_blk, &[], slow, &[]);
                    b.switch_to_block(f_blk);
                    let ap1 = addr!(s, bb, OFF_PAY);
                    let ap2 = addr!(s, cslot, OFF_PAY);
                    let fx = b.ins().load(types::F64, flags, ap1, 0);
                    let fy = b.ins().load(types::F64, flags, ap2, 0);
                    let fcc = match instr.op {
                        Op::Lt => FloatCC::LessThan,
                        Op::Le => FloatCC::LessThanOrEqual,
                        Op::Gt => FloatCC::GreaterThan,
                        Op::Ge => FloatCC::GreaterThanOrEqual,
                        Op::Eq => FloatCC::Equal,
                        _ => FloatCC::NotEqual,
                    };
                    let bit = b.ins().fcmp(fcc, fx, fy);
                    let pv = b.ins().uextend(types::I64, bit);
                    put!(s, a, iconst!(TAG_BOOL), Some(pv));
                    b.ins().jump(next, &[]);

                    b.switch_to_block(slow);
                    sp = None;
                    let st = hcall!("rua_h_compare", ip_after, a, bb, cslot, instr.op as i64);
                    check!(st, next);
                }

                // 除 / 取余 / 位运算 / 浮点：一律走 helper（除零与溢出的文案在那）。
                Op::Div | Op::Rem | Op::BitAnd | Op::BitOr | Op::BitXor | Op::Shl | Op::Shr => {
                    let st = hcall!("rua_h_arith", ip_after, a, bb, cslot, instr.op as i64);
                    check!(st, next);
                }
                Op::Neg | Op::Not => {
                    let st = hcall!("rua_h_unary", ip_after, a, bb, 0, instr.op as i64);
                    check!(st, next);
                }

                Op::CheckType => {
                    let st = hcall!("rua_h_check_type", ip_after, a, 0, 0, aux);
                    check!(st, next);
                }

                Op::Jump => {
                    // 回边是 GC 安全点：分配只会发生在调用里，而所有分配点
                    // 都夹在两条 `GcCheck`/回边之间。
                    if instr.rel() <= 0 {
                        let _ = hcall!("rua_h_gccheck", ip_after, 0, 0, 0, 0);
                    }
                    let t = target_block!(instr.rel());
                    b.ins().jump(t, &[]);
                }

                Op::JumpIf | Op::JumpIfNot => {
                    let s = sp!();
                    let tv = tag_of!(s, a);
                    let is_bool = b.ins().icmp_imm(IntCC::Equal, tv, TAG_BOOL);
                    let fast = b.create_block();
                    let slow = b.create_block();
                    b.ins().brif(is_bool, fast, &[], slow, &[]);

                    b.switch_to_block(fast);
                    let pay = addr!(s, a, OFF_PAY);
                    let p8 = b.ins().load(types::I8, flags, pay, 0);
                    let truthy = b.ins().icmp_imm(IntCC::NotEqual, p8, 0);
                    let go = if instr.op == Op::JumpIf {
                        truthy
                    } else {
                        b.ins().icmp_imm(IntCC::Equal, p8, 0)
                    };
                    let t = target_block!(instr.rel());
                    b.ins().brif(go, t, &[], next, &[]);

                    b.switch_to_block(slow);
                    sp = None;
                    let st = hcall!("rua_h_jumpif", ip_after, a, 0, 0, 0);
                    let bad = b.ins().icmp_imm(IntCC::Equal, st, 2);
                    let take = b.create_block();
                    b.ins().brif(bad, err, &[], take, &[]);
                    b.switch_to_block(take);
                    let go = b.ins().icmp_imm(
                        IntCC::Equal,
                        st,
                        if instr.op == Op::JumpIf { 1 } else { 0 },
                    );
                    let t = target_block!(instr.rel());
                    b.ins().brif(go, t, &[], next, &[]);
                }

                Op::Call | Op::CallDyn => {
                    // 调用会分配、也可能跑脚本 → 先摸一次安全点。
                    let _ = hcall!("rua_h_gccheck", ip_after, 0, 0, 0, 0);
                    let st = if instr.op == Op::Call {
                        hcall!("rua_h_call", ip_after, a, bb, 0, aux)
                    } else {
                        hcall!("rua_h_call_dyn", ip_after, a, bb, cslot, 0)
                    };
                    check!(st, next);
                }

                Op::Return => {
                    let st = hcall!("rua_h_ret", ip_after, a, 0, 0, 0);
                    let bad = b.ins().icmp_imm(IntCC::NotEqual, st, 0);
                    let ok = b.create_block();
                    b.ins().brif(bad, err, &[], ok, &[]);
                    b.switch_to_block(ok);
                    flush_steps!();
                    let z = iconst!(0i64);
                    b.ins().return_(&[z]);
                }
                Op::ReturnNone => {
                    let _ = hcall!("rua_h_ret_none", ip_after, 0, 0, 0, 0);
                    flush_steps!();
                    let z = iconst!(0i64);
                    b.ins().return_(&[z]);
                }

                other => {
                    return Err(format!("指令 {other:?} 不在 JIT 支持面里"));
                }
            }
        }

        // 走出函数体末尾：等价于解释器里"取指越界 → 按 None 返回"。
        b.switch_to_block(tail);
        let _ = hcall!("rua_h_ret_none", n as i64, 0, 0, 0, 0);
        flush_steps!();
        let z = iconst!(0i64);
        b.ins().return_(&[z]);

        b.switch_to_block(err);
        flush_steps!();
        let one = iconst!(1i64);
        b.ins().return_(&[one]);

        b.seal_all_blocks();
        b.finalize();
    }

    module
        .define_function(fid, &mut ctx)
        .map_err(|e| e.to_string())?;
    module.clear_context(&mut ctx);
    Ok(fid)
}
