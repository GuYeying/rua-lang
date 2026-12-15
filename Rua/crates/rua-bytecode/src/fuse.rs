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
//! LoadConst rN+2, #k        ; 实参一：字面常量
//! Move  rN+3, r1            ; 实参二：捕获槽（`|h| h.damage(dmg)` 的 `dmg`）
//! CallMethodDyn rN, argc    ; 方法调用，结果落在 rN
//! ...                       ; 可以重复上面几行（一个闭包体里多次调用）
//! Move  r1, rLast           ; 结果搬给返回槽
//! CheckType r1, #t
//! Return r1 / ReturnNone
//! ```
//!
//! 实参只认两种来源：**字面常量**和**捕获槽**。后者在整批里恒定（闭包环境在
//! `map` 期间不会变），所以批量内核把它读一次、每元素复用 —— 语义和逐元素读
//! 一样，只是省掉了每元素那次槽拷贝。
//!
//! 除此之外的一切 —— 算术、分支、局部变量、嵌套闭包 —— 都不认，回退。

use crate::unit::{Function, Unit};
use crate::op::Op;

/// 一次融合后的批量执行计划。**没有代码**，只有"对每个元素做哪几步、取哪一步的结果"。
///
/// 它是数据而不是函数，所以：不需要 codegen、不需要 rustc、不需要 cranelift；
/// 解释器和 AOT 执行的是同一份计划，dev 与 release 不会行为分叉。
#[derive(Clone, Debug)]
pub struct Fused {
    /// 按顺序要做的步骤（每个元素一遍）。
    pub steps: Vec<Step>,
    /// 哪一步的值是元素结果。`None` = 闭包返回空（只能用于 `for_each`）。
    pub result: Option<usize>,
}

/// 计划里的一步。
///
/// 两步都以**元素本身**为接收者 —— 不做链式（`e.pos.x`、`e.name.len()`）。链式要
/// 知道中间值的类型才能定方法目标，而那个类型只能是运行期的；一条"第一批元素刚好
/// 同型、第二批不同型"的路径不值得为一层语法糖开。链式一律回退。
#[derive(Clone, Debug)]
pub enum Step {
    /// 方法调用（`h.get()`、`h.damage(dmg)`）。
    Call(FusedCall),
    /// 字段读（`e.hp`）。对象侧的成本是"查一次字段下标"，批量路径把它提到批外。
    Field(FusedField),
}

impl Step {
    /// 这一步的指令位置。
    pub fn ip(&self) -> u32 {
        match self {
            Step::Call(c) => c.ip,
            Step::Field(f) => f.ip,
        }
    }
}

/// 一个实参从哪来。
///
/// 只有两种：编译期就定下来的常量，和闭包环境里那一格（捕获）。**没有"运行期
/// 表达式"** —— 计划是数据，数据里不能有待求值的表达式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arg {
    /// 闭包常量池里的下标。
    Const(u32),
    /// 第几个捕获槽（从 0 数，对应 `ups[i]`）。整批恒定。
    Capture(u8),
}

/// 计划里的一条调用。
#[derive(Clone, Debug)]
pub struct FusedCall {
    /// 方法名在 `Unit::symbols` 里的下标（就是 `CallMethodDyn` 的 `aux`）。
    pub sym: u32,
    /// 实参，按位置排。
    pub args: Vec<Arg>,
    /// 这条调用在闭包里的指令位置。出错时按它报位置，和走解释器时报的是同一行。
    pub ip: u32,
}

/// 计划里的一次字段读。
#[derive(Clone, Debug)]
pub struct FusedField {
    /// 字段名在 `Unit::symbols` 里的下标（就是 `GetFieldDyn` 的 `aux`）。
    pub sym: u32,
    pub ip: u32,
}

impl Fused {
    /// 计划里有要不要按"宿主方法表"解析的步骤。
    pub fn has_calls(&self) -> bool {
        self.steps.iter().any(|s| matches!(s, Step::Call(_)))
    }

    /// 计划里有字段读 —— 那么元素必须是**对象**（句柄没有字段）。
    pub fn has_fields(&self) -> bool {
        self.steps.iter().any(|s| matches!(s, Step::Field(_)))
    }

    /// 用到了几个捕获槽（最大的那个 + 1）。调用方拿它和自己的 `ups` 长度比 ——
    /// 不够就**不能**走批量内核，否则会读到别的槽。
    pub fn captures_needed(&self) -> usize {
        self.steps
            .iter()
            .filter_map(|s| match s {
                Step::Call(c) => Some(&c.args),
                Step::Field(_) => None,
            })
            .flat_map(|args| args.iter())
            .filter_map(|a| match a {
                Arg::Capture(k) => Some(*k as usize + 1),
                Arg::Const(_) => None,
            })
            .max()
            .unwrap_or(0)
    }

    /// 一句话描述，给报告用。名字优先于符号下标 —— 报告是给人看的。
    pub fn describe(&self, unit: &Unit) -> String {
        let mut s = String::new();
        for (i, step) in self.steps.iter().enumerate() {
            if i > 0 {
                s.push_str(" · ");
            }
            match step {
                Step::Field(f) => {
                    s.push_str(unit.symbol(rua_core::SymbolId(f.sym)));
                }
                Step::Call(c) => {
                    let name = unit.symbol(rua_core::SymbolId(c.sym));
                    if c.args.is_empty() {
                        s.push_str(&format!("{name}()"));
                    } else {
                        let a: Vec<String> = c
                            .args
                            .iter()
                            .map(|a| match a {
                                Arg::Const(_) => "常量".to_string(),
                                Arg::Capture(k) => format!("捕获#{k}"),
                            })
                            .collect();
                        s.push_str(&format!("{name}({})", a.join(", ")));
                    }
                }
            }
        }
        match self.result {
            Some(r) => s.push_str(&format!(" → 第 {} 步的结果", r + 1)),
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

    let mut steps: Vec<Step> = Vec::new();
    // 上一步的结果槽 —— 收尾那一句 `Move r1, rLast` 靠它认。
    let mut last: Option<u8> = None;
    // 已经被写过的槽：前面几步的结果槽、以及接收者槽。
    //
    // 为什么需要它：`Move rX, rY` 里 `Y >= params` 既可能是捕获槽，也可能是
    // 前一步的结果。后者不是常量，绝不能当捕获读 —— 否则第二个元素起就
    // 读到上一轮的值，比回退更糟。
    let mut written: Vec<u8> = Vec::new();
    let mut result = None;
    let mut i = 0usize;

    while i < code.len() {
        let ins = &code[i];

        // 形态零：`GetFieldDyn dst, r0` —— 字段读，接收者是元素本身。
        // 没有接收者搬运那一句：`e.hp` 直接拿 r0 当输入。
        if ins.op == Op::GetFieldDyn && ins.b == 0 {
            steps.push(Step::Field(FusedField {
                sym: ins.aux,
                ip: i as u32,
            }));
            written.push(ins.a);
            last = Some(ins.a);
            i += 1;
            continue;
        }

        // 形态一：接收者搬运 + 实参（常量 / 捕获）+ 调用。整段一起消费。
        if ins.op == Op::Move && ins.b == 0 {
            let recv = ins.a as usize;
            let mut j = i + 1;
            let mut args: Vec<Arg> = Vec::new();
            while let Some(x) = code.get(j) {
                let want = recv + 1 + args.len();
                if x.op == Op::LoadConst && x.a as usize == want {
                    args.push(Arg::Const(x.aux));
                    j += 1;
                    continue;
                }
                // 捕获：槽号 `>= params`（不是形参）、不是接收者、也没被前面的
                // 指令写过。三个条件缺一不可。
                if x.op == Op::Move
                    && x.a as usize == want
                    && x.b >= func.params
                    && x.b as usize != recv
                    && !written.contains(&x.b)
                {
                    args.push(Arg::Capture(x.b - func.params));
                    j += 1;
                    continue;
                }
                break;
            }
            let Some(call) = code.get(j) else {
                return Err("接收者后面没有方法调用");
            };
            if call.op != Op::CallMethodDyn {
                return Err("接收者后面不是方法调用（实参既不是常量也不是捕获）");
            }
            // `CallMethodDyn` 的约定：结果在 `a`，接收者在 `a + 1`。
            if call.a as usize + 1 != recv {
                return Err("方法调用的接收者槽对不上");
            }
            if call.b as usize != 1 + args.len() {
                return Err("实参既不是常量也不是捕获");
            }
            steps.push(Step::Call(FusedCall {
                sym: call.aux,
                args,
                ip: j as u32,
            }));
            written.push(call.a);
            written.push(recv as u8);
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
                if steps.is_empty() {
                    return Err("闭包体里没有方法调用或字段读");
                }
                result = Some(steps.len() - 1);
                break;
            }
            Op::ReturnNone => {
                if steps.is_empty() {
                    return Err("闭包体里没有方法调用或字段读");
                }
                result = None;
                break;
            }
            _ => return Err("闭包体里还有调用之外的指令（算术 / 分支 / 局部变量 / 链式访问）"),
        }
    }

    if steps.is_empty() {
        return Err("闭包体里没有方法调用或字段读");
    }
    Ok(Fused { steps, result })
}