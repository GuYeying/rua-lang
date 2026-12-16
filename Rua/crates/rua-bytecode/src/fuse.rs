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
//!
//! 唯一的例外是**折叠**（`reduce` 的闭包有两个参数）：`acc + <元素上的一步>` 这种
//! 一条算子在末尾的形状被单独认出来（`Step::Fold`）。它不复制算术语义 —— 算子交给
//! 调用方的 `Vm::arith`，和解释器执行 `Op::Add` 是同一份代码。

use crate::instr::Instr;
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
    /// 哪一步的值是元素结果。`None` = 闭包返回空（只能用于 `for_each`），
    /// 或者这是个**折叠计划**（`steps` 末尾是 `Step::Fold`，喂给它的就是各步跑完的值）。
    pub result: Option<usize>,
}

/// 计划里的一步。
///
/// 前两步都以**元素本身**为接收者 —— 不做链式（`e.pos.x`、`e.name.len()`）。链式要
/// 知道中间值的类型才能定方法目标，而那个类型只能是运行期的；一条"第一批元素刚好
/// 同型、第二批不同型"的路径不值得为一层语法糖开。链式一律回退。
#[derive(Clone, Debug)]
pub enum Step {
    /// 方法调用（`h.get()`、`h.damage(dmg)`）。
    Call(FusedCall),
    /// 字段读（`e.hp`）。对象侧的成本是"查一次字段下标"，批量路径把它提到批外。
    Field(FusedField),
    /// 折叠算子（只有 `reduce` 的闭包会有，且必定是**最后一步**）：
    /// 把前面各步跑出来的值按 `op` 折进累积值。
    ///
    /// `acc_first`：算子写的是 `acc <op> 值` 还是 `值 <op> acc`。字符串拼接、
    /// 数组拼接这类不满足交换律，顺序必须照字节码来。
    Fold(FusedFold),
}

impl Step {
    /// 这一步的指令位置。
    pub fn ip(&self) -> u32 {
        match self {
            Step::Call(c) => c.ip,
            Step::Field(f) => f.ip,
            Step::Fold(f) => f.ip,
        }
    }
}

/// 计划里的折叠算子。
#[derive(Clone, Copy, Debug)]
pub struct FusedFold {
    /// `Add` / `Sub` / `Mul` / `Div` / `Rem` 之一。语义不在这里实现 ——
    /// 批量内核把它交回 `Vm::arith`，和解释器执行同一条指令是同一份代码。
    pub op: Op,
    /// 累积值是不是左操作数。
    pub acc_first: bool,
    /// 参与折叠的那个值从哪来。
    pub value: FoldValue,
    pub ip: u32,
}

/// 折叠的另一个操作数。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FoldValue {
    /// 元素本身（`xs.reduce(0, |a, b| -> int { a + b })` 里的 `b`）。
    Element,
    /// 元素上跑完各步的结果（`|a, p| -> int { a + p.hp }` 里的 `p.hp`）。
    LastStep,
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
    /// 布尔字面量（`LoadBool` 直接带着值，不进常量池）。
    Bool(bool),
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

    /// 折叠算子在哪（只有 `reduce` 的计划有）。
    pub fn fold(&self) -> Option<&FusedFold> {
        match self.steps.last() {
            Some(Step::Fold(f)) => Some(f),
            _ => None,
        }
    }

    /// 用到了几个捕获槽（最大的那个 + 1）。调用方拿它和自己的 `ups` 长度比 ——
    /// 不够就**不能**走批量内核，否则会读到别的槽。
    pub fn captures_needed(&self) -> usize {
        self.steps
            .iter()
            .filter_map(|s| match s {
                Step::Call(c) => Some(&c.args),
                Step::Field(_) | Step::Fold(_) => None,
            })
            .flat_map(|args| args.iter())
            .filter_map(|a| match a {
                Arg::Capture(k) => Some(*k as usize + 1),
                Arg::Const(_) | Arg::Bool(_) => None,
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
                                Arg::Bool(b) => b.to_string(),
                            })
                            .collect();
                        s.push_str(&format!("{name}({})", a.join(", ")));
                    }
                }
                Step::Fold(f) => {
                    let sym = match f.op {
                        Op::Add => "+",
                        Op::Sub => "-",
                        Op::Mul => "*",
                        Op::Div => "/",
                        Op::Rem => "%",
                        _ => "?",
                    };
                    let v = match f.value {
                        FoldValue::Element => "元素",
                        FoldValue::LastStep => "前一步",
                    };
                    if f.acc_first {
                        s.push_str(&format!("累积 {sym} {v}"));
                    } else {
                        s.push_str(&format!("{v} {sym} 累积"));
                    }
                }
            }
        }
        match self.result {
            Some(r) => s.push_str(&format!(" → 第 {} 步的结果", r + 1)),
            None if self.fold().is_some() => s.push_str(" → 折成一个值"),
            None => s.push_str(" → 无返回值（只能用于 for_each 一类）"),
        }
        s
    }
}

/// 判定一个函数体能不能融合。`Err` 里是**给开发者看的**理由。
pub fn analyze(func: &Function) -> Result<Fused, &'static str> {
    // 数组方法传进来的闭包：`map` / `filter` / `for_each` / `sort_by` / `flat_map`
    // 是 1 个参数（元素），`reduce` 是 2 个（累积值 + 元素）。再多的不在适用面里。
    if func.params == 0 || func.params > 2 {
        return Err("闭包参数不是 1 个或 2 个");
    }
    let code = &func.code;
    if code.is_empty() {
        return Err("函数体是空的");
    }
    // 元素在第几个槽：1 参数的闭包是 `r0`，`reduce` 的闭包是 `r1`（`r0` 是累积值）。
    let elem: u8 = func.params - 1;
    // 累积值槽（只有 `reduce` 的闭包有）。
    let acc: Option<u8> = if func.params == 2 { Some(0) } else { None };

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
    let mut folded = false;
    let mut i = 0usize;

    while i < code.len() {
        let ins = &code[i];

        // 形态零：`GetFieldDyn dst, rElem` —— 字段读，接收者是元素本身。
        // 没有接收者搬运那一句：`e.hp` 直接拿元素槽当输入。
        if ins.op == Op::GetFieldDyn && ins.b == elem {
            steps.push(Step::Field(FusedField {
                sym: ins.aux,
                ip: i as u32,
            }));
            written.push(ins.a);
            last = Some(ins.a);
            i += 1;
            continue;
        }

        // 形态二：折叠算子（`reduce`）——`Add rD, rAcc, rX` / `Add rD, rX, rAcc`，
        // 其中 `rX` 是前一步的结果（`a + p.hp`）或者元素本身（`a + b`）。
        // 只认"累积值原样参与"这一种；累积值自己也有字段读（`acc.hp + p.hp`）时
        // 那是两条数据流，回退。
        if matches!(ins.op, Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Rem)
            && let Some(acc) = acc
        {
            let (value, other) = match last {
                Some(prev) => (FoldValue::LastStep, prev),
                None => (FoldValue::Element, elem),
            };
            let acc_first = if ins.b == acc && ins.c == other {
                Some(true)
            } else if ins.b == other && ins.c == acc {
                Some(false)
            } else {
                None
            };
            let Some(acc_first) = acc_first else {
                return Err("折叠里累积值参与了别的运算（只有 `累积 算子 一步的结果` 认）");
            };
            steps.push(Step::Fold(FusedFold {
                op: ins.op,
                acc_first,
                value,
                ip: i as u32,
            }));
            folded = true;
            written.push(ins.a);
            last = Some(ins.a);
            i += 1;
            continue;
        }

        // 形态一：接收者搬运 + 实参（常量 / 捕获）+ 调用。整段一起消费。
        if ins.op == Op::Move && ins.b == elem {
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
                // 折叠计划：结果是"折成一个值"，不是"取第几步的值"。
                result = if steps.iter().any(|s| matches!(s, Step::Fold(_))) {
                    None
                } else {
                    Some(steps.len() - 1)
                };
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

    if steps.is_empty() && !folded {
        return Err("闭包体里没有方法调用或字段读");
    }
    // 折叠算子必定在最后一步；它前面是元素上的步骤，后面不会再有步骤
    // （如果有，说明累积值又被拿去算了别的，那种形状回退）。
    if let Some(pos) = steps.iter().position(|s| matches!(s, Step::Fold(_)))
        && pos + 1 != steps.len()
    {
        return Err("折叠之后还有别的运算");
    }
    Ok(Fused { steps, result })
}

// ---------------------------------------------------------------------------
// 就地字段更新计划（`column.update`）
// ---------------------------------------------------------------------------

/// `column.update(...)` 的就地更新计划：一组**按顺序执行**的步骤。
///
/// 和 `Fused` **分开**是有意的：`Fused` 管的是"每个元素算出一个值、按收集方式
/// 拼成结果"，这里的闭包不返回值、只写元素的字段。把写字段塞进 `Fused`
/// 会让 `map` / `for_each` 的既有判定跟着变形（`disasm` 的报告也会把
/// "写字段的闭包"说成"可融合 map"），而它其实只服务列的整批写回。
///
/// 认的形状（对 `__lambda_N` 的字节码）：
///
/// ```text
/// ; 无条件更新
/// Move  a, r0                      ; 接收者别名（可选）
/// GetFieldDyn cur, (r0 | a)        ; 仅算术更新：读字段本身
/// LoadConst t, #k | Move t, cap    ; 操作数：常量或捕获（也可直接引用捕获槽）
/// Add/Sub/Mul/Div/Rem d, cur, t    ; 一条二元算术（`p.f -= x` 脱糖后同形）
/// SetFieldDyn a, (t | d)           ; 写回同一字段
///
/// ; 条件分支（if / if-else / if-else-if / match 字面量臂 都走同一套结构）
/// [Move a, r0;] GetFieldDyn cur, (r0 | a)
/// [LoadConst t, #k | Move t, cap | GetFieldDyn rhs, r0]
/// Eq/Ne/Lt/Le/Gt/Ge c, cur, t
/// JumpIfNot c -> else
///   <then 步骤...>
///   Jump -> end
/// else:
///   <else 步骤；空、或另一个 if、或一个/多个更新>
/// end:
/// ```
///
/// 条件侧还认 `!`（`Not`）与直接读 bool 字段（`if p.alive`）；分支每一侧可以
/// **多条**更新依次执行，也可以写不同的字段。认不出的形状（嵌套 if、`&&`/`||`、
/// 局部变量参与算术、方法调用、链式访问、字段作算术右操作数的
/// `p.f = k - p.f`、`p.f = p.g` 这类无算式的跨字段赋值）一律整体回退到逐行
/// 解释，语义等价。
#[derive(Clone, Debug)]
pub struct UpdatePlan {
    pub steps: Vec<UpdateStep>,
}

/// 一步：无条件更新，或一条条件分支。
#[derive(Clone, Debug)]
pub enum UpdateStep {
    Action(UpdateAction),
    Branch(UpdateBranch),
}

/// 一条条件分支：按顺序判 `arms`，第一条成立的执行它的动作；都不成立做 `otherwise`。
///
/// `if / else if / else` 链和 `match` 的字面量臂都摊平成这一个结构 ——
/// 它们本来就是同一条"顺序试探"。
#[derive(Clone, Debug)]
pub struct UpdateBranch {
    pub arms: Vec<UpdateArm>,
    /// 所有条件都不成立时的动作；没有 else（或 else 为空）= 空。
    pub otherwise: Vec<UpdateAction>,
    /// `JumpIfNot` 那条指令的位置。
    pub ip: u32,
}

/// 分支的一条臂。
#[derive(Clone, Debug)]
pub struct UpdateArm {
    pub cond: UpdateCond,
    /// 条件成立时按顺序执行的动作；空 = 空分支（`if c {}`）。
    pub actions: Vec<UpdateAction>,
}

/// 一条字段更新：`p.sym = ...`。
#[derive(Clone, Copy, Debug)]
pub struct UpdateAction {
    /// 要写的字段名在 `Unit::symbols` 里的下标（`SetFieldDyn` 的 `aux`）。
    pub sym: u32,
    /// 新值怎么算。
    pub value: UpdateValue,
    /// 写字段那条指令的位置。
    pub ip: u32,
}

/// 就地更新里"写进字段的值"从哪来。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateValue {
    /// `p.f = 源`（重置 / 批量赋值）。
    Assign(Arg),
    /// `p.f = p.f <op> 源`（`p.f += 源` 脱糖后同形）。
    Arith { op: Op, arg: Arg },
}

impl UpdateValue {
    /// 闭包里那个常量/捕获实参。
    pub fn arg(&self) -> Arg {
        match self {
            UpdateValue::Assign(a) => *a,
            UpdateValue::Arith { arg, .. } => *arg,
        }
    }
}

/// 分支条件。
#[derive(Clone, Debug)]
pub enum UpdateCond {
    /// `左 <op> 右`，至少一侧含字段。
    Cmp {
        lhs: CondValue,
        op: Op,
        rhs: CondValue,
        ip: u32,
    },
    /// 直接读一个 bool 字段（`if p.alive { ... }`）。
    BoolField(u32),
    /// `!` 取反（`if !p.alive { ... }`）。
    Not(Box<UpdateCond>),
    /// 短路与 `&&`：左边为假时不求值右边（右边的除零等错误不触发）。
    And(Box<UpdateCond>, Box<UpdateCond>),
    /// 短路或 `||`：左边为真时不求值右边。
    Or(Box<UpdateCond>, Box<UpdateCond>),
}

/// 条件里的一侧（也是条件内算术的子式）：字段、常量/捕获，或一条二元算术。
#[derive(Clone, Debug)]
pub enum CondValue {
    Field(u32),
    Scalar(Arg),
    /// `左 op 右`（如 `p.hp - d`、`d * 2`）；两侧可以继续是算术，嵌套有深度上限。
    Arith {
        op: Op,
        lhs: Box<CondValue>,
        rhs: Box<CondValue>,
    },
}

impl UpdatePlan {
    /// 用到了几个捕获槽（最大下标 + 1），调用方拿它和自己的 `ups` 长度比。
    pub fn captures_needed(&self) -> usize {
        let mut args = Vec::new();
        self.args_into(&mut args);
        args.iter()
            .filter_map(|a| match a {
                Arg::Capture(k) => Some(*k as usize + 1),
                Arg::Const(_) | Arg::Bool(_) => None,
            })
            .max()
            .unwrap_or(0)
    }

    /// 计划引用到的全部 `Arg`（顺序稳定、未去重）。调用方拿它一次性解析常量/捕获。
    pub fn args(&self) -> Vec<Arg> {
        let mut out = Vec::new();
        self.args_into(&mut out);
        out
    }

    fn args_into(&self, out: &mut Vec<Arg>) {
        for step in &self.steps {
            match step {
                UpdateStep::Action(a) => out.push(a.value.arg()),
                UpdateStep::Branch(b) => {
                    for arm in &b.arms {
                        cond_args(&arm.cond, out);
                        for a in &arm.actions {
                            out.push(a.value.arg());
                        }
                    }
                    for a in &b.otherwise {
                        out.push(a.value.arg());
                    }
                }
            }
        }
    }

    /// 计划要读/写的全部字段名下标（去重）。
    pub fn fields(&self) -> Vec<u32> {
        let mut out = Vec::new();
        for step in &self.steps {
            match step {
                UpdateStep::Action(a) => push_field(&mut out, a.sym),
                UpdateStep::Branch(b) => {
                    for arm in &b.arms {
                        cond_fields(&arm.cond, &mut out);
                        for a in &arm.actions {
                            push_field(&mut out, a.sym);
                        }
                    }
                    for a in &b.otherwise {
                        push_field(&mut out, a.sym);
                    }
                }
            }
        }
        out
    }

    /// 一句话描述，给 `rua disasm` 的报告用。
    pub fn describe(&self, unit: &Unit) -> String {
        self.steps
            .iter()
            .map(|step| match step {
                UpdateStep::Action(a) => action_text(unit, a),
                UpdateStep::Branch(b) => {
                    let mut s = String::new();
                    for (i, arm) in b.arms.iter().enumerate() {
                        if i > 0 {
                            s.push_str(" else ");
                        }
                        s.push_str(&format!(
                            "if {} {{ {} }}",
                            cond_text(unit, &arm.cond),
                            actions_text(unit, &arm.actions)
                        ));
                    }
                    if !b.otherwise.is_empty() {
                        if !s.is_empty() {
                            s.push_str(" else ");
                        }
                        s.push_str(&format!("{{ {} }}", actions_text(unit, &b.otherwise)));
                    }
                    s
                }
            })
            .collect::<Vec<_>>()
            .join("; ")
    }
}

fn cond_args(c: &UpdateCond, out: &mut Vec<Arg>) {
    match c {
        UpdateCond::Cmp { lhs, rhs, .. } => {
            cond_value_args(lhs, out);
            cond_value_args(rhs, out);
        }
        UpdateCond::BoolField(_) => {}
        UpdateCond::Not(inner) => cond_args(inner, out),
        UpdateCond::And(l, r) | UpdateCond::Or(l, r) => {
            cond_args(l, out);
            cond_args(r, out);
        }
    }
}

fn cond_value_args(v: &CondValue, out: &mut Vec<Arg>) {
    match v {
        CondValue::Field(_) => {}
        CondValue::Scalar(a) => out.push(*a),
        CondValue::Arith { lhs, rhs, .. } => {
            cond_value_args(lhs, out);
            cond_value_args(rhs, out);
        }
    }
}

fn push_field(out: &mut Vec<u32>, f: u32) {
    if !out.contains(&f) {
        out.push(f);
    }
}

fn cond_fields(c: &UpdateCond, out: &mut Vec<u32>) {
    match c {
        UpdateCond::Cmp { lhs, rhs, .. } => {
            cond_value_fields(lhs, out);
            cond_value_fields(rhs, out);
        }
        UpdateCond::BoolField(f) => push_field(out, *f),
        UpdateCond::Not(inner) => cond_fields(inner, out),
        UpdateCond::And(l, r) | UpdateCond::Or(l, r) => {
            cond_fields(l, out);
            cond_fields(r, out);
        }
    }
}

fn cond_value_fields(v: &CondValue, out: &mut Vec<u32>) {
    match v {
        CondValue::Field(f) => push_field(out, *f),
        CondValue::Scalar(_) => {}
        CondValue::Arith { lhs, rhs, .. } => {
            cond_value_fields(lhs, out);
            cond_value_fields(rhs, out);
        }
    }
}

fn arg_text(a: Arg) -> String {
    match a {
        Arg::Const(_) => "常量".to_string(),
        Arg::Capture(k) => format!("捕获#{k}"),
        Arg::Bool(b) => b.to_string(),
    }
}

fn op_text(op: Op) -> &'static str {
    match op {
        Op::Add => "+",
        Op::Sub => "-",
        Op::Mul => "*",
        Op::Div => "/",
        Op::Rem => "%",
        Op::Eq => "==",
        Op::Ne => "!=",
        Op::Lt => "<",
        Op::Le => "<=",
        Op::Gt => ">",
        Op::Ge => ">=",
        _ => "?",
    }
}

fn action_text(unit: &Unit, a: &UpdateAction) -> String {
    let name = unit.symbol(rua_core::SymbolId(a.sym));
    match a.value {
        UpdateValue::Assign(x) => format!("{name} = {}", arg_text(x)),
        UpdateValue::Arith { op, arg } => {
            format!("{name} = {name} {} {}", op_text(op), arg_text(arg))
        }
    }
}

fn actions_text(unit: &Unit, actions: &[UpdateAction]) -> String {
    if actions.is_empty() {
        return "{}".to_string();
    }
    actions
        .iter()
        .map(|a| action_text(unit, a))
        .collect::<Vec<_>>()
        .join("; ")
}

fn cond_value_text(unit: &Unit, v: &CondValue, nested: bool) -> String {
    match v {
        CondValue::Field(f) => unit.symbol(rua_core::SymbolId(*f)).to_string(),
        CondValue::Scalar(a) => arg_text(*a),
        CondValue::Arith { op, lhs, rhs } => {
            let s = format!(
                "{} {} {}",
                cond_value_text(unit, lhs, true),
                op_text(*op),
                cond_value_text(unit, rhs, true)
            );
            if nested {
                format!("({s})")
            } else {
                s
            }
        }
    }
}

fn cond_prec(c: &UpdateCond) -> u8 {
    match c {
        UpdateCond::Or(..) => 1,
        UpdateCond::And(..) => 2,
        _ => 3,
    }
}

fn cond_text(unit: &Unit, c: &UpdateCond) -> String {
    cond_text_prec(unit, c, 0)
}

/// 条件文本，按 `||` < `&&` < 原子 的优先级补括号（只影响可读性，不改树）。
fn cond_text_prec(unit: &Unit, c: &UpdateCond, parent: u8) -> String {
    let prec = cond_prec(c);
    let s = match c {
        UpdateCond::Cmp { lhs, op, rhs, .. } => format!(
            "{} {} {}",
            cond_value_text(unit, lhs, false),
            op_text(*op),
            cond_value_text(unit, rhs, false)
        ),
        UpdateCond::BoolField(f) => unit.symbol(rua_core::SymbolId(*f)).to_string(),
        UpdateCond::Not(inner) => format!("!({})", cond_text(unit, inner)),
        UpdateCond::And(l, r) => format!(
            "{} && {}",
            cond_text_prec(unit, l, prec),
            cond_text_prec(unit, r, prec)
        ),
        UpdateCond::Or(l, r) => format!(
            "{} || {}",
            cond_text_prec(unit, l, prec),
            cond_text_prec(unit, r, prec)
        ),
    };
    if prec < parent {
        format!("({s})")
    } else {
        s
    }
}

/// 抽象解释时一个槽里装的东西。只够认"元素 / 常量 / 捕获 / 字段读 / 一条算术 /
/// 一次比较 / 一个取反"。
#[derive(Clone, Debug)]
enum Sym {
    /// 元素本身（`r0` 或它的别名）。
    Elem,
    /// 常量或捕获。
    Scalar(Arg),
    /// 从元素上读出来的字段（`sym`）。
    Field(u32),
    /// 一条二元算术的结果。
    Arith(Op, Box<Sym>, Box<Sym>),
    /// 一次比较的结果。
    Cmp {
        lhs: Box<Sym>,
        op: Op,
        rhs: Box<Sym>,
        ip: u32,
    },
    /// `!` 的结果。
    Not(Box<Sym>),
    /// 短路与的合并结果（`&&`）。
    And(Box<Sym>, Box<Sym>),
    /// 短路或的合并结果（`||`）。
    Or(Box<Sym>, Box<Sym>),
    /// `LoadNone` 写出来的空值（收尾会遇到）。
    NoneVal,
    /// 没见过/没法认的值（只在收尾搬运里出现，参与运算一律判否）。
    Unknown,
}

/// 判定一个函数体能不能作为 `column.update` 的就地更新计划。
/// `Err` 里是给开发者看的理由（和 `analyze` 一样，是纯函数）。
pub fn analyze_update(func: &Function) -> Result<UpdatePlan, &'static str> {
    if func.params != 1 {
        return Err("update 的闭包只接收一个参数（行元素）");
    }
    let code = &func.code;
    if code.is_empty() {
        return Err("函数体是空的");
    }
    let parser = UpdateParser { func, code };
    // 槽 0 是唯一的参数（元素）；捕获槽从 `params`（=1）起铺（读时惰性识别）。
    let mut slots: Vec<Option<Sym>> = vec![None; 256];
    slots[0] = Some(Sym::Elem);
    let block = parser.parse_block(&mut slots, 0, code.len())?;
    if !block.terminated {
        return Err("函数体没有返回");
    }
    if block.steps.is_empty() {
        return Err("闭包体里没有字段赋值");
    }
    Ok(UpdatePlan {
        steps: block.steps,
    })
}

struct UpdateParser<'a> {
    func: &'a Function,
    code: &'a [Instr],
}

struct ParsedBlock {
    steps: Vec<UpdateStep>,
    terminated: bool,
}

/// 一条等合并点的短路跳转：`&&` 的 `JumpIfNot` 或 `||` 的 `JumpIf`。
/// 跳过去的路径留着左值，顺序落下来的路径把右值算进了同一个槽。
struct PendingMerge {
    target: usize,
    slot: u8,
    lhs: Sym,
    /// true = `&&`（JumpIfNot），false = `||`（JumpIf）。
    and: bool,
}

fn jump_target(pc: usize, ins: &Instr) -> usize {
    (pc as isize + 1 + ins.rel() as isize) as usize
}

impl UpdateParser<'_> {
    /// 读一个操作数槽：写过的按抽象值取；没写过且落在捕获区就是捕获
    /// （编译器的操作数快路径会让算术/比较/赋值**直接**引用捕获槽，不经 Move）。
    fn read(&self, slots: &[Option<Sym>], s: u8) -> Sym {
        if let Some(v) = &slots[s as usize] {
            v.clone()
        } else if s >= self.func.params {
            Sym::Scalar(Arg::Capture(s - self.func.params))
        } else {
            Sym::Unknown
        }
    }

    /// 解析 `[start, end)` 内的指令序列。遇到 `Return` 就停（`terminated = true`）。
    fn parse_block(
        &self,
        slots: &mut Vec<Option<Sym>>,
        start: usize,
        end: usize,
    ) -> Result<ParsedBlock, &'static str> {
        let mut steps: Vec<UpdateStep> = Vec::new();
        let mut pending: Vec<PendingMerge> = Vec::new();
        let mut pc = start;
        while pc < end {
            // 到达短路跳转的合并点：跳过去的左值和顺序落下来的右值合成一个条件。
            // LIFO：共享同一个合并点的多条 `&&`（`a && b && c`）从里往外合。
            while let Some(top) = pending.last().map(|p| p.target) {
                if top == pc {
                    let p = pending.pop().expect("pending is non-empty");
                    let rhs = self.read(slots, p.slot);
                    let merged = if p.and {
                        Sym::And(Box::new(p.lhs), Box::new(rhs))
                    } else {
                        Sym::Or(Box::new(p.lhs), Box::new(rhs))
                    };
                    slots[p.slot as usize] = Some(merged);
                } else if top < pc {
                    return Err("短路条件跳转越过了合并点");
                } else {
                    break;
                }
            }
            if pc >= end {
                break;
            }
            let ins = &self.code[pc];
            match ins.op {
                Op::Move => {
                    let v = self.read(slots, ins.b);
                    slots[ins.a as usize] = Some(v);
                    pc += 1;
                }
                Op::LoadConst => {
                    slots[ins.a as usize] = Some(Sym::Scalar(Arg::Const(ins.aux)));
                    pc += 1;
                }
                Op::LoadBool => {
                    slots[ins.a as usize] = Some(Sym::Scalar(Arg::Bool(ins.b != 0)));
                    pc += 1;
                }
                Op::LoadNone => {
                    slots[ins.a as usize] = Some(Sym::NoneVal);
                    pc += 1;
                }
                Op::CheckType => pc += 1,
                Op::GetFieldDyn => {
                    if !matches!(self.read(slots, ins.b), Sym::Elem) {
                        return Err("字段读的接收者不是元素本身");
                    }
                    slots[ins.a as usize] = Some(Sym::Field(ins.aux));
                    pc += 1;
                }
                Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Rem => {
                    let l = self.read(slots, ins.b);
                    let r = self.read(slots, ins.c);
                    slots[ins.a as usize] = Some(Sym::Arith(ins.op, Box::new(l), Box::new(r)));
                    pc += 1;
                }
                Op::Eq | Op::Ne | Op::Lt | Op::Le | Op::Gt | Op::Ge => {
                    let l = self.read(slots, ins.b);
                    let r = self.read(slots, ins.c);
                    slots[ins.a as usize] = Some(Sym::Cmp {
                        lhs: Box::new(l),
                        op: ins.op,
                        rhs: Box::new(r),
                        ip: pc as u32,
                    });
                    pc += 1;
                }
                Op::Not => {
                    let v = self.read(slots, ins.b);
                    slots[ins.a as usize] = Some(Sym::Not(Box::new(v)));
                    pc += 1;
                }
                Op::SetFieldDyn => {
                    if !matches!(self.read(slots, ins.a), Sym::Elem) {
                        return Err("写字段的接收者不是元素本身");
                    }
                    let v = self.read(slots, ins.b);
                    steps.push(UpdateStep::Action(action_from(ins.aux, v, pc as u32)?));
                    pc += 1;
                }
                Op::JumpIfNot => {
                    let target = jump_target(pc, ins);
                    if target <= pc + 1 || target > end {
                        return Err("条件跳转的目标不在这一段里");
                    }
                    // `&&` 的左半段：`JumpIfNot` 跳过的只是右半段的求值，不是分支
                    // 的终点。分支终点的 target 前一条必是 then 段收尾的 Jump。
                    let is_branch = target >= 1 && self.code[target - 1].op == Op::Jump;
                    if !is_branch {
                        let lhs = self.read(slots, ins.a);
                        pending.push(PendingMerge {
                            target,
                            slot: ins.a,
                            lhs,
                            and: true,
                        });
                        pc += 1;
                        continue;
                    }
                    let cond = cond_from(self.read(slots, ins.a))?;
                    let l_else = target;
                    let jpos = l_else - 1;
                    let Some(jump) = self.code.get(jpos) else {
                        return Err("条件分支缺收尾跳转");
                    };
                    if jump.op != Op::Jump {
                        return Err("条件分支的 then 段没有以 Jump 收尾");
                    }
                    let l_end = jump_target(jpos, jump);
                    if l_end < l_else || l_end > end {
                        return Err("条件分支的结束跳转越界");
                    }
                    // then 段 [pc+1, l_else-1)（不含收尾那条 Jump）
                    let mut then_slots = slots.clone();
                    let then_blk = self.parse_block(&mut then_slots, pc + 1, l_else - 1)?;
                    if then_blk.terminated {
                        return Err("分支里有 return");
                    }
                    let then_actions = all_actions(then_blk.steps)?;
                    // else 段 [l_else, l_end)
                    let mut else_slots = slots.clone();
                    let else_blk = self.parse_block(&mut else_slots, l_else, l_end)?;
                    if else_blk.terminated {
                        return Err("分支里有 return");
                    }
                    let (arms, otherwise) = branch_tail(cond, then_actions, else_blk.steps)?;
                    steps.push(UpdateStep::Branch(UpdateBranch {
                        arms,
                        otherwise,
                        ip: pc as u32,
                    }));
                    pc = l_end;
                }
                Op::JumpIf => {
                    // `||` 的左半段：为真就直接跳到右半段之后（跳过右半段求值）。
                    let target = jump_target(pc, ins);
                    if target <= pc + 1 || target > end {
                        return Err("条件跳转的目标不在这一段里");
                    }
                    let lhs = self.read(slots, ins.a);
                    pending.push(PendingMerge {
                        target,
                        slot: ins.a,
                        lhs,
                        and: false,
                    });
                    pc += 1;
                }
                Op::Jump => {
                    // 合并点的收尾跳转：`match` 的 `_` 臂 / 值位置的分支终点就是
                    // 这一段的末尾，指向 `end` 的 Jump 当作"段到此为止"跳过。
                    if jump_target(pc, ins) == end {
                        pc += 1;
                    } else {
                        return Err("出现了找不到归属的 Jump");
                    }
                }
                Op::Return | Op::ReturnNone => {
                    if !pending.is_empty() {
                        return Err("短路条件没有落到合并点");
                    }
                    return Ok(ParsedBlock {
                        steps,
                        terminated: true,
                    });
                }
                _ => {
                    return Err(
                        "闭包体里还有更新之外的指令（分支 / 局部变量 / 调用 / 链式访问）",
                    );
                }
            }
        }
        if !pending.is_empty() {
            return Err("短路条件没有落到合并点");
        }
        Ok(ParsedBlock {
            steps,
            terminated: false,
        })
    }
}

fn all_actions(steps: Vec<UpdateStep>) -> Result<Vec<UpdateAction>, &'static str> {
    let mut out = Vec::with_capacity(steps.len());
    for s in steps {
        match s {
            UpdateStep::Action(a) => out.push(a),
            UpdateStep::Branch(_) => return Err("分支里还嵌了分支（嵌套 if 暂不支持）"),
        }
    }
    Ok(out)
}

/// 把 else 段并进当前分支：空 / 一组动作 = `otherwise`；只含一个分支 = `else if`
/// 链（把它摊平成后续的臂）。
fn branch_tail(
    cond: UpdateCond,
    then_actions: Vec<UpdateAction>,
    else_steps: Vec<UpdateStep>,
) -> Result<(Vec<UpdateArm>, Vec<UpdateAction>), &'static str> {
    if else_steps.is_empty() {
        return Ok((
            vec![UpdateArm {
                cond,
                actions: then_actions,
            }],
            Vec::new(),
        ));
    }
    let has_branch = else_steps
        .iter()
        .any(|s| matches!(s, UpdateStep::Branch(_)));
    if has_branch {
        if else_steps.len() == 1 {
            let mut it = else_steps.into_iter();
            if let Some(UpdateStep::Branch(inner)) = it.next() {
                let mut arms = Vec::with_capacity(inner.arms.len() + 1);
                arms.push(UpdateArm {
                    cond,
                    actions: then_actions,
                });
                arms.extend(inner.arms);
                return Ok((arms, inner.otherwise));
            }
        }
        return Err("else 段里有分支和别的步骤混在一起");
    }
    let otherwise = all_actions(else_steps)?;
    Ok((
        vec![UpdateArm {
            cond,
            actions: then_actions,
        }],
        otherwise,
    ))
}

fn cond_from(sym: Sym) -> Result<UpdateCond, &'static str> {
    match sym {
        Sym::Cmp { lhs, op, rhs, ip } => {
            // 两侧都允许是常量/捕获（如 `d != 0` 这种短路守卫）：逐行判一个
            // 每趟恒定的比较，语义与解释器一致。
            let l = cond_value_from(*lhs)?;
            let r = cond_value_from(*rhs)?;
            Ok(UpdateCond::Cmp { lhs: l, op, rhs: r, ip })
        }
        Sym::Field(f) => Ok(UpdateCond::BoolField(f)),
        Sym::Not(inner) => Ok(UpdateCond::Not(Box::new(cond_from(*inner)?))),
        Sym::And(l, r) => Ok(UpdateCond::And(
            Box::new(cond_from(*l)?),
            Box::new(cond_from(*r)?),
        )),
        Sym::Or(l, r) => Ok(UpdateCond::Or(
            Box::new(cond_from(*l)?),
            Box::new(cond_from(*r)?),
        )),
        _ => Err(
            "条件不是一次字段比较（支持 `p.f <op> 常量/捕获`、`p.f <op> p.g`、bool 字段、`&&`/`||`、简单算术）",
        ),
    }
}

/// 条件里的算术深度上限：超过就回退，避免病态嵌套把求值递归拖深。
const COND_ARITH_MAX_DEPTH: usize = 16;

/// 把抽象值转成条件一侧的表达式：字段、常量/捕获，或一条（可嵌套的）二元算术。
fn cond_value_from(sym: Sym) -> Result<CondValue, &'static str> {
    cond_value_from_depth(sym, 0)
}

fn cond_value_from_depth(sym: Sym, depth: usize) -> Result<CondValue, &'static str> {
    if depth > COND_ARITH_MAX_DEPTH {
        return Err("条件里的算术嵌套太深");
    }
    match sym {
        Sym::Field(f) => Ok(CondValue::Field(f)),
        Sym::Scalar(a) => Ok(CondValue::Scalar(a)),
        Sym::Arith(op, l, r) => Ok(CondValue::Arith {
            op,
            lhs: Box::new(cond_value_from_depth(*l, depth + 1)?),
            rhs: Box::new(cond_value_from_depth(*r, depth + 1)?),
        }),
        _ => Err("条件只认 字段 / 常量 / 算术 的比较"),
    }
}

fn action_from(sym: u32, val: Sym, ip: u32) -> Result<UpdateAction, &'static str> {
    let value = match val {
        Sym::Scalar(arg) => UpdateValue::Assign(arg),
        Sym::Arith(op, l, r) => match (*l, *r) {
            (Sym::Field(s), Sym::Scalar(arg)) if s == sym => {
                UpdateValue::Arith { op, arg }
            }
            _ => {
                return Err(
                    "更新的算术只认 `字段 op 常量/捕获`（字段在左，另一边是常量或捕获）",
                );
            }
        },
        _ => return Err("写字段的值不是常量、捕获或一条算术"),
    };
    Ok(UpdateAction { sym, value, ip })
}
