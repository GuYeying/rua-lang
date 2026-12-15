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
use cranelift_codegen::ir::{AbiParam, FuncRef, InstBuilder, MemFlags, types};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Variable};
use cranelift_module::{FuncId, Linkage, Module};

use rua_bytecode::builtin::{decode_callee, is_host};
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
///
/// `direct`：允许发"生成码直接调生成码"（ADR-063）。只该在 AOT 置真 —— 那里所有
/// 函数编进同一个 `ObjectModule`、符号 `rua_aot_fn_{idx}` 稳定，且"谁编了"在构建期
/// 全知；JIT 是逐函数 `JITModule` + `Linkage::Local`，拿不到同样保证。
pub fn emit<M: Module>(
    module: &mut M,
    unit: &Unit,
    idx: usize,
    linkage: Linkage,
    name: &str,
    direct: bool,
) -> Result<FuncId, String> {
    let f = &unit.functions[idx];
    let n = f.code.len();

    // `(vm, base, func, sp) -> 栈根指针`（0 = 出错）
    let mut sig = module.make_signature();
    for _ in 0..4 {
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
        // 第 4 个参数：`stack.as_ptr()`，由调用方递下来（ADR-062）。
        // 有了它，函数入口就不用再调一次 `rua_h_stack_ptr`。
        let sparg = b.block_params(entry)[3];

        // 执行过的字节码条数。**放 SSA 变量，不放栈槽**：一指令一块的形状下
        // 它每块都要 +1，放栈槽就成了一条"存了马上取"的串行依赖（store
        // forwarding 每次 5 个周期），实测比机器码本身还贵。
        let cnt_var = Variable::from_u32(1);
        b.declare_var(cnt_var, types::I64);
        let zero = b.ins().iconst(types::I64, 0);
        b.def_var(cnt_var, zero);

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

        // 值栈基址：`stack.as_ptr() + base * 16`，一个 SSA 变量。
        //
        // 关键在于**槽号是编译期常量**：`slot * 16 + 字段偏移` 可以整个当成
        // load/store 的位移，地址计算一条指令都不剩。旧写法每访问一次都做
        // `base + slot`、`*16`、`+ sp`、`+ 偏移` 四条算术 —— 一条 `Move` 要算
        // 四个地址、十六条 ALU，直译出来的东西大半在算地址。
        //
        // 只有 `ensure()` 会 realloc，而它只在调用类 helper 里发生；那时重算一次。
        let sb_var = Variable::from_u32(0);
        b.declare_var(sb_var, types::I64);
        // `stack.as_ptr()`（栈根）。出口要把它交给调用方：调用链上任何一层都可能
        // 触发 `ensure()` 扩容，只有最新那个根指针是有效的（ADR-063）。
        // 它是 `sb - base*16` 的等价物，单独留一个变量是为了出口处不必再算减法。
        let root_var = Variable::from_u32(2);
        b.declare_var(root_var, types::I64);
        let base16 = b.ins().imul_imm(base, SLOT);
        macro_rules! sb_fresh {
            () => {{
                let fr = hrefs["rua_h_stack_ptr"];
                let call = b
                    .ins()
                    .call(fr, &[p, base, base, funcarg, base, base, base, base]);
                let sp = b.inst_results(call)[0];
                b.def_var(root_var, sp);
                b.ins().iadd(sp, base16)
            }};
        }
        let sb0 = b.ins().iadd(sparg, base16);
        b.def_var(root_var, sparg);
        b.def_var(sb_var, sb0);
        macro_rules! sb {
            () => {
                b.use_var(sb_var)
            };
        }

        /// 槽号 → 常量字节位移。
        macro_rules! off {
            ($slot:expr, $o:expr) => {
                ($slot * SLOT + $o) as i32
            };
        }

        macro_rules! tag_of {
            ($sb:expr, $slot:expr) => {{
                let t8 = b.ins().load(types::I8, flags, $sb, off!($slot, OFF_TAG));
                b.ins().uextend(types::I64, t8)
            }};
        }

        macro_rules! pay_of {
            ($sb:expr, $slot:expr) => {{ b.ins().load(types::I64, flags, $sb, off!($slot, OFF_PAY)) }};
        }

        /// 写一个值：标签那 8 字节（含 7 字节填充）一次写掉，再写载荷。
        ///
        /// 旧写法是"清零 16 字节 + 写标签 + 写载荷"四条 store。标签值本身是
        /// 高 7 字节为 0 的 i64，一次 8 字节 store 就把标签与填充一起摆平了 ——
        /// 每个值定义省两条 store，而值定义是这种直译里最密的东西。
        macro_rules! put {
            ($sb:expr, $slot:expr, $tag:expr, $pay:expr) => {{
                let t = $tag;
                b.ins().store(flags, t, $sb, off!($slot, OFF_TAG));
                match $pay {
                    Some(pv) => {
                        b.ins().store(flags, pv, $sb, off!($slot, OFF_PAY));
                    }
                    None => {
                        let z = iconst!(0i64);
                        b.ins().store(flags, z, $sb, off!($slot, OFF_PAY));
                    }
                }
            }};
        }

        /// 浮点版本：标签写 `Float`，载荷按 `f64` 存。
        macro_rules! put_f64 {
            ($sb:expr, $slot:expr, $val:expr) => {{
                let tf = iconst!(TAG_FLOAT);
                b.ins().store(flags, tf, $sb, off!($slot, OFF_TAG));
                b.ins().store(flags, $val, $sb, off!($slot, OFF_PAY));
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
                b.inst_results(call)[0]
            }};
        }

        /// 会进 `ensure()` 的 helper（调用族）：**返回值就是新的栈基址**，0 = 出错。
        ///
        /// 以前它返回状态码，之后还要再调一次 `rua_h_stack_ptr` 把栈指针要回来
        /// （因为 `ensure()` 可能 realloc）—— 每个 `Call` 因此多穿一道门。
        /// 现在地址直接从同一次调用里回来：成功时 `ptr + base*16` 就是新值栈，
        /// 失败时 `ptr == 0`。栈是 `Vec<Value>`，`as_ptr()` 不可能为 0。
        macro_rules! hcall_alloc {
            ($name:literal, $ip:expr, $a:expr, $bb:expr, $c:expr, $aux:expr) => {{
                let ptr = hcall!($name, $ip, $a, $bb, $c, $aux);
                let sb = b.ins().iadd(ptr, base16);
                b.def_var(root_var, ptr);
                b.def_var(sb_var, sb);
                ptr
            }};
        }

        /// `hcall_alloc!` 的取值检查：0 表示 helper 已经把错误放进 `jit_err`。
        macro_rules! check_ptr {
            ($ptr:expr, $next:expr) => {{
                let bad = b.ins().icmp_imm(IntCC::Equal, $ptr, 0);
                b.ins().brif(bad, err, &[], $next, &[]);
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
                let c = b.use_var(cnt_var);
                let fr = hrefs["rua_h_steps"];
                let call = b.ins().call(fr, &[p, c, c, c, c, c, c, c]);
                let _ = b.inst_results(call);
            }};
        }

        // 可达性：不可达的块只放一条 `jump tail` 收尾。
        //
        // 为什么需要它：`sp` 现在是块参数（SSA 变量），而"在没有前驱的块里
        // 用变量"是 Cranelift 明确拒绝的形状。不可达块里的指令本来一条都不会
        // 执行（与解释器一致：控制流到不了），所以给个终止符就行。
        let mut reach = vec![false; n];
        if n > 0 {
            reach[0] = true;
            let mut work: Vec<usize> = vec![0];
            while let Some(ip) = work.pop() {
                let instr = f.code[ip];
                let mut go = |t: i64| {
                    if t >= 0 && (t as usize) < n && !reach[t as usize] {
                        reach[t as usize] = true;
                        work.push(t as usize);
                    }
                };
                match instr.op {
                    Op::Jump => go(ip as i64 + 1 + instr.rel() as i64),
                    Op::JumpIf | Op::JumpIfNot => {
                        go(ip as i64 + 1 + instr.rel() as i64);
                        go(ip as i64 + 1);
                    }
                    Op::Return | Op::ReturnNone | Op::Panic => {}
                    _ => go(ip as i64 + 1),
                }
            }
        }

        // 类型旁表 → 每个槽的静态种类：`0` 未知、`1` int、`2` float。
        //
        // 只认这两个：别的类型（string / array / 对象）的快路径各有各的形状，
        // 先拿标量开刀。判据是 `type_id`（`Ty::type_id()`：内建段从 `0x100` 起，
        // int 是第三位、float 第四位）+ 不可空。
        //
        // 这张表的可靠性来自发射器：标注过的槽**每次写**都会补一条 `CheckType`
        // （`emit_check`），所以"槽里一定是 int"是运行期兜过的，不是猜的。
        let mut slot_kind = vec![0u8; f.frame_slots as usize];
        for st in &f.type_meta {
            if st.nullable {
                continue;
            }
            let k = match st.type_id {
                0x103 => 1u8, // Ty::Int
                0x104 => 2,   // Ty::Float
                _ => continue,
            };
            if let Some(cell) = slot_kind.get_mut(st.slot as usize) {
                *cell = k;
            }
        }

        // 旁表只认识**源码里的变量**。`i += 1` 里的 `1` 住在编译器临时槽里
        // （`LoadConst r8 #1`），旁表里没有它，于是那条 `Add` 还是要跑整套 tag 分派。
        //
        // 补一张前向 must 分析：沿 CFG 传播"这个槽的值直接来自一条已知标量的
        // `LoadConst`，且之后没被写过"。交汇处取交集（一边是 int、另一边 float
        // 就退化成未知）。写操作一律先杀后生，控制流指令不杀 —— 这份保守让
        // 结论只可能少、不会错。
        let n_instr = f.code.len();
        let base_kind = slot_kind.clone();
        let mut fact_out: Vec<Vec<u8>> = vec![base_kind.clone(); n_instr];
        let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n_instr];
        for ip in 0..n_instr {
            let instr = f.code[ip];
            let mut add = |t: i64| {
                if t >= 0 && (t as usize) < n_instr {
                    preds[t as usize].push(ip);
                }
            };
            match instr.op {
                Op::Jump => add(ip as i64 + 1 + instr.rel() as i64),
                Op::JumpIf | Op::JumpIfNot => {
                    add(ip as i64 + 1 + instr.rel() as i64);
                    add(ip as i64 + 1);
                }
                Op::Return | Op::ReturnNone | Op::Panic => {}
                _ => add(ip as i64 + 1),
            }
        }
        // 一条指令对"已知标量槽"的影响。
        let transfer = |k: &[u8], ip: usize| -> Vec<u8> {
            let mut o = k.to_vec();
            let instr = f.code[ip];
            let a = instr.a as usize;
            let no_write = matches!(
                instr.op,
                Op::Jump
                    | Op::JumpIf
                    | Op::JumpIfNot
                    | Op::GcCheck
                    | Op::Nop
                    | Op::Return
                    | Op::ReturnNone
                    | Op::Panic
                    | Op::CheckType
            );
            if !no_write && a < o.len() {
                o[a] = 0;
            }
            if instr.op == Op::LoadConst && a < o.len() {
                o[a] = match f.consts.at(instr.aux) {
                    Const::Int(_) => 1,
                    Const::Float(_) => 2,
                    _ => 0,
                };
            }
            // 算术结果也是确定的：int 配 int 得 int、float 配 float 得 float。
            // `x = x * 1.0000001 + 0.5` 里第一个 `Mul` 的结果就是这么拿到
            // 类型的 —— 不然第二条 `Add` 又要跑整套分派。
            if matches!(instr.op, Op::Add | Op::Sub | Op::Mul) && a < o.len() {
                let eff = |slot: usize| {
                    base_kind
                        .get(slot)
                        .copied()
                        .filter(|v| *v != 0)
                        .unwrap_or_else(|| k.get(slot).copied().unwrap_or(0))
                };
                let kb = eff(instr.b as usize);
                let kc = eff(instr.c as usize);
                o[a] = if kb == 1 && kc == 1 {
                    1
                } else if kb == 2 && kc == 2 {
                    2
                } else {
                    0
                };
            }
            o
        };
        let mut fact_in: Vec<Vec<u8>> = vec![base_kind.clone(); n_instr];
        let mut changed = true;
        while changed {
            changed = false;
            for ip in 0..n_instr {
                let newin = if ip == 0 || preds[ip].is_empty() {
                    base_kind.clone()
                } else {
                    let mut acc = fact_out[preds[ip][0]].clone();
                    for p in &preds[ip][1..] {
                        for (i, v) in acc.iter_mut().enumerate() {
                            if *v != fact_out[*p][i] {
                                *v = 0;
                            }
                        }
                    }
                    acc
                };
                if newin != fact_in[ip] {
                    fact_in[ip] = newin.clone();
                    changed = true;
                }
                let out = transfer(&newin, ip);
                if out != fact_out[ip] {
                    fact_out[ip] = out;
                    changed = true;
                }
            }
        }

        /// 两层：`base_kind` 是**槽的声明**（旁表），写多少次都成立 —— 发射器
        /// 在每次写之后都补了 `CheckType`，槽里不可能是别的类型；`fact_in` 只是
        /// 临时槽的一条流事实，写就失效。
        macro_rules! kind_of {
            ($ip:expr, $slot:expr) => {{
                let idx = $slot as usize;
                match base_kind.get(idx) {
                    Some(k) if *k != 0 => *k,
                    _ => fact_in[$ip].get(idx).copied().unwrap_or(0),
                }
            }};
        }

        if std::env::var_os("RUA_AOT_FACT").is_some() {
            eprintln!(";; baseline {:?}", base_kind);
            for ip in 0..n_instr {
                eprintln!(";; {:2} {:?} {}", ip, fact_in[ip], f.code[ip].op as u32);
            }
        }

        b.ins().jump(blocks[0], &[]);

        for (ip, instr) in f.code.iter().enumerate() {
            b.switch_to_block(blocks[ip]);
            if !reach[ip] {
                // 不可达块：给它一个终止符，但不碰任何变量 —— "在没有前驱的块
                // 里用变量"会被 Cranelift 拒掉。这条 `return` 永远不会执行到。
                let one = b.ins().iconst(types::I64, 1);
                b.ins().return_(&[one]);
                continue;
            }
            // 进块即计数：抛错的指令也算执行过，与解释器 `steps += 1` 对齐。
            let c = b.use_var(cnt_var);
            let c = b.ins().iadd_imm(c, 1);
            b.def_var(cnt_var, c);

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
                    let s = sb!();
                    let lo = b.ins().load(types::I64, flags, s, off!(bb, 0));
                    let hi = b.ins().load(types::I64, flags, s, off!(bb, 8));
                    b.ins().store(flags, lo, s, off!(a, 0));
                    b.ins().store(flags, hi, s, off!(a, 8));
                    b.ins().jump(next, &[]);
                }

                Op::LoadConst => match f.consts.at(instr.aux) {
                    // 常量池里是什么编的时候就知道了 —— 直接展开。
                    Const::Int(v) => {
                        let s = sb!();
                        let pv = iconst!(v);
                        put!(s, a, iconst!(TAG_INT), Some(pv));
                        b.ins().jump(next, &[]);
                    }
                    Const::Bool(v) => {
                        let s = sb!();
                        let pv = iconst!(if v { 1i64 } else { 0i64 });
                        put!(s, a, iconst!(TAG_BOOL), Some(pv));
                        b.ins().jump(next, &[]);
                    }
                    // 浮点常量也直接展开：它在池子里就是 `f64`，没有任何理由
                    // 为它回一次 Rust。浮点循环每轮两条 `LoadConst`，这是那
                    // 两个 helper 调用的来源。
                    Const::Float(v) => {
                        let s = sb!();
                        let pv = b.ins().f64const(v);
                        put_f64!(s, a, pv);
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
                    // 类型旁表说两个操作数都是确定标量：直接算，一条 tag 判断都不发。
                    // 这是静态 tier 的第一条快路径（ADR-054）。
                    match (kind_of!(ip, bb), kind_of!(ip, cslot)) {
                        (1, 1) => {
                            let s = sb!();
                            let x = pay_of!(s, bb);
                            let y = pay_of!(s, cslot);
                            let (res, of) = match instr.op {
                                Op::Add => b.ins().sadd_overflow(x, y),
                                Op::Sub => b.ins().ssub_overflow(x, y),
                                _ => b.ins().smul_overflow(x, y),
                            };
                            // 溢出仍要走 helper：那里抛的是与解释器一字不差的文案。
                            let slow = b.create_block();
                            let done = b.create_block();
                            b.ins().brif(of, slow, &[], done, &[]);
                            b.switch_to_block(done);
                            put!(s, a, iconst!(TAG_INT), Some(res));
                            b.ins().jump(next, &[]);
                            b.switch_to_block(slow);
                            let st =
                                hcall!("rua_h_arith", ip_after, a, bb, cslot, instr.op as i64);
                            check!(st, next);
                            continue;
                        }
                        (2, 2) => {
                            let s = sb!();
                            let fx = b.ins().load(types::F64, flags, s, off!(bb, OFF_PAY));
                            let fy = b.ins().load(types::F64, flags, s, off!(cslot, OFF_PAY));
                            let fz = match instr.op {
                                Op::Add => b.ins().fadd(fx, fy),
                                Op::Sub => b.ins().fsub(fx, fy),
                                _ => b.ins().fmul(fx, fy),
                            };
                            put_f64!(s, a, fz);
                            b.ins().jump(next, &[]);
                            continue;
                        }
                        _ => {}
                    }
                    // 两条快路径：int 配 int、float 配 float 都在机器码里算。
                    // 溢出或类型不配对回 helper —— 那里抛的是与解释器一字不差的那条错。
                    let s = sb!();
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
                    let fx = b.ins().load(types::F64, flags, s, off!(bb, OFF_PAY));
                    let fy = b.ins().load(types::F64, flags, s, off!(cslot, OFF_PAY));
                    let fz = match instr.op {
                        Op::Add => b.ins().fadd(fx, fy),
                        Op::Sub => b.ins().fsub(fx, fy),
                        _ => b.ins().fmul(fx, fy),
                    };
                    put_f64!(s, a, fz);
                    b.ins().jump(next, &[]);

                    b.switch_to_block(slow);
                    let st = hcall!("rua_h_arith", ip_after, a, bb, cslot, instr.op as i64);
                    check!(st, next);
                }

                Op::Lt | Op::Le | Op::Gt | Op::Ge | Op::Eq | Op::Ne => {
                    // 同 `Add`：两边都是确定标量就不发 tag 判断。
                    match (kind_of!(ip, bb), kind_of!(ip, cslot)) {
                        (1, 1) => {
                            let s = sb!();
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
                            continue;
                        }
                        (2, 2) => {
                            let s = sb!();
                            let fx = b.ins().load(types::F64, flags, s, off!(bb, OFF_PAY));
                            let fy = b.ins().load(types::F64, flags, s, off!(cslot, OFF_PAY));
                            // 静态已知两边都是 float 时也躲不开 NaN：解释器的排序走
                            // `partial_cmp`，NaN 参与就是 `None` → 抛"无法比较"。
                            // 这里必须先判 `Unordered` 再交给 helper（ADR-064）。
                            if !matches!(instr.op, Op::Eq | Op::Ne) {
                                let unord = b.ins().fcmp(FloatCC::Unordered, fx, fy);
                                let ok_blk = b.create_block();
                                let nan_blk = b.create_block();
                                b.ins().brif(unord, nan_blk, &[], ok_blk, &[]);
                                b.switch_to_block(nan_blk);
                                let st = hcall!(
                                    "rua_h_compare",
                                    ip_after,
                                    a,
                                    bb,
                                    cslot,
                                    instr.op as i64
                                );
                                check!(st, next);
                                b.switch_to_block(ok_blk);
                            }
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
                            continue;
                        }
                        _ => {}
                    }
                    let s = sb!();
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
                    //
                    // **`==` / `!=` 与四个排序要分开**：解释器的排序靠
                    // `partial_cmp`，`NaN` 参与时它是 `None` → 抛"无法比较"；
                    // 而 `fcmp` 只会静默给 false。少了下面那道 `Unordered` 检查，
                    // AOT 就会在该报错的地方给出一个值（ADR-064 抓到的第一个）。
                    // `==` / `!=` 走 `values_equal`，`NaN != NaN` 本来为真，无需检查。
                    b.switch_to_block(probe);
                    let f1 = b.ins().icmp_imm(IntCC::Equal, tb, TAG_FLOAT);
                    let f2 = b.ins().icmp_imm(IntCC::Equal, tc, TAG_FLOAT);
                    let both_f = b.ins().band(f1, f2);
                    let f_blk = b.create_block();
                    b.ins().brif(both_f, f_blk, &[], slow, &[]);
                    b.switch_to_block(f_blk);
                    let fx = b.ins().load(types::F64, flags, s, off!(bb, OFF_PAY));
                    let fy = b.ins().load(types::F64, flags, s, off!(cslot, OFF_PAY));
                    if !matches!(instr.op, Op::Eq | Op::Ne) {
                        // 有 NaN 就交给 helper，让它按解释器那份逻辑抛错。
                        let unord = b.ins().fcmp(FloatCC::Unordered, fx, fy);
                        let ord_blk = b.create_block();
                        b.ins().brif(unord, slow, &[], ord_blk, &[]);
                        b.switch_to_block(ord_blk);
                    }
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
                    //
                    // 落点本身就是 `GcCheck` 时不再补一次 —— 跳过去第一件事
                    // 就是同一个检查，白花一次调用。
                    if instr.rel() <= 0 {
                        let t = ip_after + instr.rel() as i64;
                        // 前端把安全点插在回边**前一条**（`GcCheck` 紧跟 `Jump`），
                        // 落点也可能本身就是 `GcCheck`。两种都算已经检查过。
                        let before = ip > 0 && f.code[ip - 1].op == Op::GcCheck;
                        let at_target =
                            t >= 0 && (t as usize) < n && f.code[t as usize].op == Op::GcCheck;
                        if !before && !at_target {
                            let _ = hcall!("rua_h_gccheck", ip_after, 0, 0, 0, 0);
                        }
                    }
                    let t = target_block!(instr.rel());
                    b.ins().jump(t, &[]);
                }

                Op::JumpIf | Op::JumpIfNot => {
                    let s = sb!();
                    let tv = tag_of!(s, a);
                    let is_bool = b.ins().icmp_imm(IntCC::Equal, tv, TAG_BOOL);
                    let fast = b.create_block();
                    let slow = b.create_block();
                    b.ins().brif(is_bool, fast, &[], slow, &[]);

                    b.switch_to_block(fast);
                    let p8 = b.ins().load(types::I8, flags, s, off!(a, OFF_PAY));
                    let truthy = b.ins().icmp_imm(IntCC::NotEqual, p8, 0);
                    let go = if instr.op == Op::JumpIf {
                        truthy
                    } else {
                        b.ins().icmp_imm(IntCC::Equal, p8, 0)
                    };
                    let t = target_block!(instr.rel());
                    b.ins().brif(go, t, &[], next, &[]);

                    b.switch_to_block(slow);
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
                    // 调用会分配、也可能跑脚本 —— 安全点由 helper 自己摸（`h_call`
                    // 进门第一件事就是处理 `gc_pending`）。以前这里先单独调一次
                    // `rua_h_gccheck`，等于每次调用多穿一道 Rust 门，而保证完全相同。
                    //
                    // AOT 且被调方**构建期可判**为"纯脚本函数 + 参数个数对得上 +
                    // 在支持面里"时，直接 `call rua_aot_fn_{idx}`（ADR-063）：
                    // `h_call` 的解码/分派、`jit_lookup`、`jit_call` 的 Rust 进出全部
                    // 消失，只剩一次准备帧（`h_ensure`）+ 一次直接调用。
                    //
                    // 其余一切情况（动态调用、内建/宿主、支持面外、参数个数不符）
                    // 照旧走 `h_call` —— 这条退路必须保留，否则"支持面"会变成
                    // "能编就得能调"的硬约束。
                    let mut direct_done = false;
                    let is_script = !decode_callee(aux as u32).0 && !is_host(aux as u32);
                    if instr.op == Op::Call && direct && is_script {
                        let t = aux as usize;
                        let ok = unit.functions.get(t).is_some_and(|cf| {
                            cf.params as i64 == bb && crate::can_compile(unit, t)
                        });
                        if ok {
                            let cf = &unit.functions[t];
                            let cname = format!("rua_aot_fn_{t}");
                            let cid = module
                                .declare_function(&cname, Linkage::Export, &sig)
                                .map_err(|e| e.to_string())?;
                            let fr = module.declare_func_in_func(cid, b.func);

                            // 被调方帧：基址 `base + a + 1`，`h_ensure` 一次把
                            // GC 安全点、扩容、清帧槽做掉。
                            let nb = b.ins().iadd_imm(base, (a + 1) as i64);
                            let argc_v = iconst!(bb);
                            let slots_v = iconst!(cf.frame_slots as i64);
                            let ef = hrefs["rua_h_ensure"];
                            let c0 = b.ins().call(
                                ef,
                                &[p, nb, argc_v, slots_v, slots_v, slots_v, slots_v, slots_v],
                            );
                            let sp0 = b.inst_results(c0)[0];
                            let prep = b.create_block();
                            check_ptr!(sp0, prep);
                            b.switch_to_block(prep);

                            let tv = iconst!(t as i64);
                            let c1 = b.ins().call(fr, &[p, nb, tv, sp0]);
                            // 被调方可能扩容，回来的是**新的栈根**：必须消费。
                            let sp1 = b.inst_results(c1)[0];
                            b.def_var(root_var, sp1);
                            let sb1 = b.ins().iadd(sp1, base16);
                            b.def_var(sb_var, sb1);
                            check_ptr!(sp1, next);
                            direct_done = true;
                        }
                    }
                    if !direct_done {
                        let ptr = if instr.op == Op::Call {
                            hcall_alloc!("rua_h_call", ip_after, a, bb, 0, aux)
                        } else {
                            hcall_alloc!("rua_h_call_dyn", ip_after, a, bb, cslot, 0)
                        };
                        check_ptr!(ptr, next);
                    }
                }

                // 容器 / 对象 / 字符串：语义在 `Vm::op_*`，这里只是把参数摆好。
                // 这些指令不进内联集合 —— 一条 helper 调用和解释器一次分派等价，
                // 收益来自"同函数里其余指令变成机器码"。
                Op::NewArray => {
                    let st = hcall!("rua_h_new_array", ip_after, a, bb, 0, 0);
                    check!(st, next);
                }
                Op::ArrayPush => {
                    let st = hcall!("rua_h_array_push", ip_after, a, bb, 0, 0);
                    check!(st, next);
                }
                Op::ArrayLen => {
                    let st = hcall!("rua_h_array_len", ip_after, a, bb, 0, 0);
                    check!(st, next);
                }
                Op::ArrayGet => {
                    let st = hcall!("rua_h_array_get", ip_after, a, bb, cslot, 0);
                    check!(st, next);
                }
                Op::ArraySet => {
                    let st = hcall!("rua_h_array_set", ip_after, a, bb, cslot, 0);
                    check!(st, next);
                }
                Op::NewDict => {
                    let st = hcall!("rua_h_new_dict", ip_after, a, bb, 0, 0);
                    check!(st, next);
                }
                Op::DictLen => {
                    let st = hcall!("rua_h_dict_len", ip_after, a, bb, 0, 0);
                    check!(st, next);
                }
                Op::DictGet => {
                    let st = hcall!("rua_h_dict_get", ip_after, a, bb, cslot, 0);
                    check!(st, next);
                }
                Op::DictSet => {
                    let st = hcall!("rua_h_dict_set", ip_after, a, bb, cslot, 0);
                    check!(st, next);
                }
                Op::DictEntry => {
                    let st = hcall!("rua_h_dict_entry", ip_after, a, bb, cslot, aux);
                    check!(st, next);
                }
                Op::NewObject => {
                    let st = hcall!("rua_h_new_object", ip_after, a, 0, 0, aux);
                    check!(st, next);
                }
                Op::NewColumn => {
                    let st = hcall!("rua_h_new_column", ip_after, a, 0, 0, aux);
                    check!(st, next);
                }
                Op::InitField => {
                    let st = hcall!("rua_h_init_field", ip_after, a, bb, 0, aux);
                    check!(st, next);
                }
                Op::GetFieldDyn => {
                    let st = hcall!("rua_h_get_field", ip_after, a, bb, cslot, aux);
                    check!(st, next);
                }
                // 静态下标这条路在 AOT 上仍是 helper：对象字段住在 `Vm` 的
                // arena 里，codegen 拿不到那条索引路径（容器/对象的指令一律
                // 不进内联集合）。差别只在 helper 里少一次按名字的线性扫。
                // 真正省成一条 `mov` 要等"字段内联进对象"那一步。
                Op::LoadField => {
                    let st = hcall!("rua_h_load_field", ip_after, a, bb, cslot, aux);
                    check!(st, next);
                }
                // 写同理：`c` 传字段下标，helper 里少一次按名字的线性扫。
                // 这里换错下标不会有任何崩溃 —— 只会安静地改坏另一个字段。
                Op::StoreField => {
                    let st = hcall!("rua_h_store_field", ip_after, a, bb, cslot, aux);
                    check!(st, next);
                }
                Op::SetFieldDyn => {
                    let st = hcall!("rua_h_set_field", ip_after, a, bb, 0, aux);
                    check!(st, next);
                }
                Op::ToString => {
                    let st = hcall!("rua_h_to_string", ip_after, a, bb, 0, 0);
                    check!(st, next);
                }
                Op::ToInt => {
                    let st = hcall!("rua_h_to_int", ip_after, a, bb, 0, 0);
                    check!(st, next);
                }
                Op::ToFloat => {
                    let st = hcall!("rua_h_to_float", ip_after, a, bb, 0, 0);
                    check!(st, next);
                }
                Op::IsType => {
                    let st = hcall!("rua_h_is_type", ip_after, a, bb, 0, aux);
                    check!(st, next);
                }
                Op::CheckNotNone => {
                    let st = hcall!("rua_h_check_not_none", ip_after, a, 0, 0, 0);
                    check!(st, next);
                }
                Op::ConcatN => {
                    let st = hcall!("rua_h_concat_n", ip_after, a, bb, cslot, 0);
                    check!(st, next);
                }
                Op::CallMethodDyn => {
                    // 同 `Call`：安全点在 helper 里，栈指针也从同一次调用里回来。
                    let ptr = hcall_alloc!("rua_h_call_method", ip_after, a, bb, 0, aux);
                    check_ptr!(ptr, next);
                }
                Op::Panic => {
                    let _ = hcall!("rua_h_panic", ip_after, a, 0, 0, 0);
                    b.ins().jump(err, &[]);
                }
                // `?`：0 继续、1 抛错、2 已把返回值放进 `jit_ret` —— 立刻出函数。
                //
                // 它是唯一一个"返回值不是栈指针"的调用类 helper（要表达三种状态），
                // 所以这里仍旧单取一次栈指针。`?` 不是热路径，这笔钱不值得为它改协议。
                Op::TryPropagate => {
                    let st = hcall!("rua_h_try_propagate", ip_after, a, bb, 0, 0);
                    let frac = sb_fresh!();
                    b.def_var(sb_var, frac);
                    let is_err = b.ins().icmp_imm(IntCC::Equal, st, 1);
                    let probe = b.create_block();
                    b.ins().brif(is_err, err, &[], probe, &[]);
                    b.switch_to_block(probe);
                    let is_prop = b.ins().icmp_imm(IntCC::Equal, st, 2);
                    let cont = b.create_block();
                    let out = b.create_block();
                    b.ins().brif(is_prop, out, &[], cont, &[]);
                    b.switch_to_block(out);
                    flush_steps!();
                    let r = b.use_var(root_var);
                    b.ins().return_(&[r]);
                    b.switch_to_block(cont);
                    b.ins().jump(next, &[]);
                }

                Op::Return => {
                    let st = hcall!("rua_h_ret", ip_after, a, 0, 0, 0);
                    let bad = b.ins().icmp_imm(IntCC::NotEqual, st, 0);
                    let ok = b.create_block();
                    b.ins().brif(bad, err, &[], ok, &[]);
                    b.switch_to_block(ok);
                    flush_steps!();
                    let r = b.use_var(root_var);
                    b.ins().return_(&[r]);
                }
                Op::ReturnNone => {
                    let _ = hcall!("rua_h_ret_none", ip_after, 0, 0, 0, 0);
                    flush_steps!();
                    let r = b.use_var(root_var);
                    b.ins().return_(&[r]);
                }

                other => {
                    return Err(format!("instruction {other:?} is outside the JIT supported set"));
                }
            }
        }

        // 走出函数体末尾：等价于解释器里"取指越界 → 按 None 返回"。
        b.switch_to_block(tail);
        let _ = hcall!("rua_h_ret_none", n as i64, 0, 0, 0, 0);
        flush_steps!();
        let r = b.use_var(root_var);
        b.ins().return_(&[r]);

        b.switch_to_block(err);
        flush_steps!();
        // 0 = 出错（`jit_err` 已由 helper 写好）。栈指针不可能是 0，哨兵不会误判。
        let z = iconst!(0i64);
        b.ins().return_(&[z]);

        b.seal_all_blocks();
        b.finalize();
    }

    // 看 CLIF：`RUA_AOT_CLIF=1` 把每个函数的中间表示打出来。
    // 判断"某条字节码到底变成几条机器指令"只能看这一层 —— 字节码条数
    // 和最终指令条数是两回事（典型：`LoadConst int` 会被折进 `iadd` 的立即数）。
    if std::env::var_os("RUA_AOT_CLIF").is_some() {
        eprintln!(";; ---------------- {} ----------------", f.name);
        eprintln!("{}", ctx.func.display());
    }

    module
        .define_function(fid, &mut ctx)
        .map_err(|e| e.to_string())?;
    module.clear_context(&mut ctx);
    Ok(fid)
}
