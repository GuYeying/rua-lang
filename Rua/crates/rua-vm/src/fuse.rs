//! 闭包体融合（ADR-088）：把"一串句柄方法调用"的闭包体识别出来，交给批量内核
//! 直接驱动，不再逐元素开帧、进解释器。
//!
//! **这一层只做判定，不做执行。** 判定是纯函数（`&Function` 进、`Fused` 出），
//! 所以 `rua disasm` 能拿它做报告、VM 能拿它做缓存，两边看到的是同一个结论 ——
//! "为什么没融合"只有一个答案来源。
//!
//! **白名单原则**：认出什么算什么，认不出就整体回退到原路径。不做"部分融合"
//! （前半段快、后半段解释），那种语义上说得通、但"哪几条融了"会变成不可推理
//! 的随机性，调试时没人查得动。
//!
//! 认的形状（对 `__lambda_N` 的字节码，见 `rua disasm`）：
//!
//! ```text
//! Move  rN+1, r0            ; 接收者 = 闭包第一个参数
//! LoadConst rN+2, #k        ; 0..n 个字面常量实参
//! CallMethodDyn rN, argc    ; 方法调用，结果落在 rN
//! ...                       ; 可以重复上面三行（一个闭包体里多次调用）
//! Move  r1, rLast           ; 结果搬给返回槽
//! CheckType r1, #t
//! Return r1 / ReturnNone
//! ```
//!
//! 除此之外的一切 —— 算术、分支、局部变量、捕获（读 `r0` 以外的槽）、
//! 非常量实参、嵌套闭包 —— 都不认，回退。

use rua_bytecode::{Function, Op, Unit};

/// 一次融合后的批量调用计划。**没有代码**，只有"调哪些方法、传什么常量"。
///
/// 它是数据而不是函数，所以：不需要 codegen、不需要 rustc、不需要 cranelift；
/// 解释器和 AOT 执行的是同一份计划，dev 与 release 不会行为分叉。
#[derive(Clone, Debug)]
pub struct Fused {
    /// 按顺序要做的调用（每个元素一遍）。
    pub calls: Vec<FusedCall>,
    /// 哪一条调用的返回值是元素结果。`None` = 闭包返回空（只能用于 `for_each`）。
    pub result: Option<usize>,
}

/// 计划里的一条调用。
#[derive(Clone, Debug)]
pub struct FusedCall {
    /// 方法名在 `Unit::symbols` 里的下标（就是 `CallMethodDyn` 的 `aux`）。
    pub sym: u32,
    /// 实参在闭包常量池里的下标。**只能是常量** —— 变量实参会让计划依赖运行期状态。
    pub arg_consts: Vec<u32>,
    /// 这条调用在闭包里的指令位置。出错时按它报位置，和走解释器时报的是同一行。
    pub ip: u32,
}

impl Fused {
    /// 一句话描述，给报告用。方法名优先于符号下标 —— 报告是给人看的。
    pub fn describe(&self, unit: &Unit) -> String {
        let mut s = String::new();
        for (i, c) in self.calls.iter().enumerate() {
            if i > 0 {
                s.push_str(" · ");
            }
            let name = unit.symbol(rua_core::SymbolId(c.sym));
            if c.arg_consts.is_empty() {
                s.push_str(&format!("{name}()"));
            } else {
                s.push_str(&format!("{name}({} 个常量实参)", c.arg_consts.len()));
            }
        }
        match self.result {
            Some(r) => s.push_str(&format!(" → 第 {} 条的结果", r + 1)),
            None => s.push_str(" → 无返回值（只能用于 for_each 一类）"),
        }
        s
    }
}

/// 判定一个函数体能不能融合。`Err` 里是**给开发者看的**理由。
pub fn analyze(func: &Function) -> Result<Fused, &'static str> {
    // 数组方法传进来的闭包只有一个参数（元素）。多参数的不在这个机制的适用面里。
    if func.params != 1 {
        return Err("闭包参数不是 1 个");
    }
    let code = &func.code;
    if code.is_empty() {
        return Err("函数体是空的");
    }

    let mut calls: Vec<FusedCall> = Vec::new();
    // 上一条调用的结果槽 —— 收尾那一句 `Move r1, rLast` 靠它认。
    let mut last: Option<u8> = None;
    let mut result = None;
    let mut i = 0usize;

    while i < code.len() {
        let ins = &code[i];

        // 形态一：接收者搬运 + 常量实参 + 调用。三行一起消费。
        if ins.op == Op::Move && ins.b == 0 {
            let recv = ins.a as usize;
            let mut j = i + 1;
            let mut args: Vec<u32> = Vec::new();
            while j < code.len()
                && code[j].op == Op::LoadConst
                && code[j].a as usize == recv + 1 + args.len()
            {
                args.push(code[j].aux);
                j += 1;
            }
            let Some(call) = code.get(j) else {
                return Err("接收者后面没有方法调用");
            };
            if call.op != Op::CallMethodDyn {
                return Err("接收者后面不是方法调用");
            }
            // `CallMethodDyn` 的约定：结果在 `a`，接收者在 `a + 1`。
            if call.a as usize + 1 != recv {
                return Err("方法调用的接收者槽对不上");
            }
            if call.b as usize != 1 + args.len() {
                return Err("实参不是字面常量");
            }
            calls.push(FusedCall {
                sym: call.aux,
                arg_consts: args,
                ip: j as u32,
            });
            last = Some(call.a);
            i = j + 1;
            continue;
        }

        match ins.op {
            // 收尾：把结果槽搬到返回槽。
            Op::Move => {
                if Some(ins.b) != last {
                    return Err("出现了和调用结果无关的 Move");
                }
                i += 1;
            }
            // 返回类型的运行期断言，和结果搬运是同一件事，可以跳过。
            Op::CheckType => i += 1,
            Op::Return => {
                if calls.is_empty() {
                    return Err("闭包体里没有方法调用");
                }
                result = Some(calls.len() - 1);
                break;
            }
            Op::ReturnNone => {
                if calls.is_empty() {
                    return Err("闭包体里没有方法调用");
                }
                result = None;
                break;
            }
            _ => return Err("闭包体里还有调用之外的指令（算术 / 分支 / 局部变量 / 捕获）"),
        }
    }

    if calls.is_empty() {
        return Err("闭包体里没有方法调用");
    }
    Ok(Fused { calls, result })
}