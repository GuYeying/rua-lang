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

/// `column.update(|p| { p.f = p.f op 常量/捕获 })` 的就地更新计划。
///
/// 和 `Fused` **分开**是有意的：`Fused` 管的是"每个元素算出一个值、按收集方式
/// 拼成结果"，这里的闭包不返回值、只写元素的一个字段。把写字段塞进 `Fused`
/// 会让 `map` / `for_each` 的既有判定跟着变形（`disasm` 的报告也会把
/// "写字段的闭包"说成"可融合 map"），而它其实只服务列的整批写回。
///
/// 认的形状（对 `__lambda_N` 的字节码）：
///
/// ```text
/// Move        a, r0              ; 接收者别名（可选）
/// GetFieldDyn cur, (r0 | a)      ; 仅算术更新：读字段本身
/// LoadConst   t, #k              ; 操作数：常量
/// Move        t, rCapture        ; 或者捕获槽
/// Add/Sub/Mul/Div/Rem d, cur, t  ; 一条二元算术（`p.f -= x` 脱糖后同形）
/// SetFieldDyn a, (t | d)         ; 写回同一字段
/// LoadNone / Move / CheckType / Return   ; 收尾
/// ```
///
/// 认不出的形状（多字段、分支、局部变量、方法调用、链式访问、字段作右操作数
/// 的算术、`p.f = p.mp` 这类跨字段赋值）一律回退到逐行解释，语义等价。
#[derive(Clone, Debug)]
pub struct UpdatePlan {
    /// 要写的字段名在 `Unit::symbols` 里的下标（`SetFieldDyn` 的 `aux`）。
    pub sym: u32,
    /// 新值怎么算。
    pub value: UpdateValue,
    /// 写字段那条指令的位置（报告与错误定位用）。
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

impl UpdatePlan {
    /// 用到了几个捕获槽（最大下标 + 1），调用方拿它和自己的 `ups` 长度比。
    pub fn captures_needed(&self) -> usize {
        match self.value.arg() {
            Arg::Capture(k) => k as usize + 1,
            Arg::Const(_) => 0,
        }
    }

    /// 一句话描述，给 `rua disasm` 的报告用。
    pub fn describe(&self, unit: &Unit) -> String {
        let name = unit.symbol(rua_core::SymbolId(self.sym));
        let arg = |a: Arg| match a {
            Arg::Const(_) => "常量".to_string(),
            Arg::Capture(k) => format!("捕获#{k}"),
        };
        match self.value {
            UpdateValue::Assign(a) => format!("{name} = {}", arg(a)),
            UpdateValue::Arith { op, arg: a } => {
                let sym = match op {
                    Op::Add => "+",
                    Op::Sub => "-",
                    Op::Mul => "*",
                    Op::Div => "/",
                    Op::Rem => "%",
                    _ => "?",
                };
                format!("{name} = {name} {sym} {}", arg(a))
            }
        }
    }
}

/// 抽象解释时一个槽里装的东西。只够认"元素 / 常量 / 捕获 / 字段读 / 一条算术"。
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
    /// `LoadNone` 写出来的空值（收尾会遇到）。
    NoneVal,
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
    // 槽 0 是唯一的参数（元素）；捕获槽从 `params`（=1）起铺。
    let mut slots: Vec<Option<Sym>> = vec![None; 256];
    slots[0] = Some(Sym::Elem);
    // 读一个操作数槽：写过的按抽象值取；没写过且落在捕获区就是捕获
    // （编译器的操作数快路径会让算术/赋值**直接**引用捕获槽，不经 Move）。
    let read = |slots: &Vec<Option<Sym>>, s: u8| -> Result<Sym, &'static str> {
        if let Some(v) = &slots[s as usize] {
            Ok(v.clone())
        } else if s >= func.params {
            Ok(Sym::Scalar(Arg::Capture(s - func.params)))
        } else {
            Err("读了未赋值的槽")
        }
    };
    let mut write: Option<(u32, Sym, u32)> = None;
    let mut terminated = false;

    for (i, ins) in code.iter().enumerate() {
        match ins.op {
            Op::Move => {
                let v = read(&slots, ins.b)?;
                slots[ins.a as usize] = Some(v);
            }
            Op::LoadConst => {
                slots[ins.a as usize] = Some(Sym::Scalar(Arg::Const(ins.aux)));
            }
            Op::LoadNone => {
                slots[ins.a as usize] = Some(Sym::NoneVal);
            }
            Op::GetFieldDyn => {
                if !matches!(read(&slots, ins.b)?, Sym::Elem) {
                    return Err("字段读的接收者不是元素本身");
                }
                slots[ins.a as usize] = Some(Sym::Field(ins.aux));
            }
            Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Rem => {
                let l = read(&slots, ins.b)?;
                let r = read(&slots, ins.c)?;
                slots[ins.a as usize] = Some(Sym::Arith(ins.op, Box::new(l), Box::new(r)));
            }
            Op::SetFieldDyn => {
                if !matches!(read(&slots, ins.a)?, Sym::Elem) {
                    return Err("写字段的接收者不是元素本身");
                }
                let v = read(&slots, ins.b)?;
                if write.is_some() {
                    return Err("一次更新只能写一个字段");
                }
                write = Some((ins.aux, v, i as u32));
            }
            // 与 `analyze` 同一口径：返回类型断言是收尾的一部分，跳过。
            Op::CheckType => {}
            Op::Return | Op::ReturnNone => {
                terminated = true;
                break;
            }
            _ => {
                return Err(
                    "闭包体里还有更新之外的指令（分支 / 局部变量 / 调用 / 链式访问）",
                );
            }
        }
    }

    if !terminated {
        return Err("函数体没有返回");
    }
    let Some((sym, val, ip)) = write else {
        return Err("闭包体里没有字段赋值");
    };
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
    Ok(UpdatePlan { sym, value, ip })
}