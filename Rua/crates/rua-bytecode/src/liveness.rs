//! 活跃槽分析（ADR-067 §9）。
//!
//! 无栈协程要回答一个**字节码层**的问题：挂在一条 `Op::Await` 上时，这个帧里
//! 哪几格槽还活着？活着的那几格要打包进协程对象，醒来按**原槽号**写回。
//!
//! 为什么这套分析在这里便宜：寄存器字节码里每个操作数就是槽号（编译期常量），
//! `r!(a)` 里的 `a` 直接写进指令。所以"谁读谁写"是逐条指令的局部事实，
//! 活跃集合只是一次反向数据流。
//!
//! **过近似安全，过小致命**：多留一格只是多复制一个值；少留一格就是恢复时
//! 那个变量变成 `None`（静默算错）。所以这张表的原则是"拿不准就把槽当读、
//! 拿不准就别标写"。这条原则比"省一格"重要。

use crate::instr::Instr;
use crate::op::Op;
use crate::unit::Function;

/// 一个挂起点：哪条指令、第几个状态号、醒来要写回哪些槽。
///
/// `state` 现在只是"第几个 `Await`"，等 AOT 那套状态机要用它当 resume 表的下标，
/// 所以从一开始就跟 `ip` 分开编号（`ip` 会随优化变，状态号不该跟着变）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SuspendPoint {
    /// `Op::Await` 所在的 ip。恢复时**重跑这一条**（它还没把值写进目标槽）。
    pub ip: u32,
    /// 状态号，等于它在 `suspend_points()` 结果里的下标。
    pub state: u32,
    /// 醒来时要按原槽号写回的值：升序。
    pub live: Vec<u16>,
}

/// 一条指令读了哪些槽、写了哪些槽（都是**窗口内槽号**）。
///
/// 拿不准的情况一律按"读"处理，且**不标写** —— 见文件头的原则。
pub fn access(i: &Instr) -> (Vec<u16>, Vec<u16>) {
    let a = i.a as u16;
    let b = i.b as u16;
    let c = i.c as u16;
    match i.op {
        Op::Nop | Op::GcCheck | Op::Jump | Op::ReturnNone => (Vec::new(), Vec::new()),

        // 建闭包（ADR-082）：写 `a`，读 `b..b+c` 那段捕获窗口。
        //
        // 以前这里跟 `Nop` 一组，理由是"v1 不生成这条指令"。现在它真的会生成：
        // 漏掉这些读，`await` 前建、`await` 后用的闭包在恢复时环境会变成
        // 一堆 `None` —— 正是本文件开头说的"过小致命"。
        Op::Closure => {
            let reads = (0..c).map(|k| b + k).collect();
            (reads, vec![a])
        }

        // 只写：目标是槽 `a`
        Op::LoadConst
        | Op::LoadNone
        | Op::LoadBool
        | Op::NewObject
        | Op::NewArray
        | Op::NewColumn
        | Op::NewDict
        | Op::LoadModule
        | Op::LoadGlobal => (Vec::new(), vec![a]),

        // 写 `a`、读 `b`
        Op::Move
        | Op::Neg
        | Op::Not
        | Op::ToInt
        | Op::ToFloat
        | Op::ToString
        | Op::TypeOf
        | Op::ArrayLen
        | Op::DictLen
        | Op::GetFieldDyn
        | Op::LoadField
        | Op::LoadMember => (vec![b], vec![a]),

        // 挂起点：`b` 是被等的东西，`a` 是结果落点
        Op::Await | Op::MakeFuture => (vec![b], vec![a]),

        // 写 `a`、读 `b c`
        Op::Add
        | Op::Sub
        | Op::Mul
        | Op::Div
        | Op::Rem
        | Op::BitAnd
        | Op::BitOr
        | Op::BitXor
        | Op::Shl
        | Op::Shr
        | Op::Eq
        | Op::Ne
        | Op::Lt
        | Op::Le
        | Op::Gt
        | Op::Ge
        | Op::ArrayGet
        | Op::DictGet
        | Op::ConcatN => (vec![b, c], vec![a]),

        // `a` 既可能是被检查的值也可能是落点：两头都算（多留一格不致命）
        Op::IsType => (vec![a, b], vec![a]),
        Op::TryPropagate => (vec![a, b], vec![a]),

        // 只读：`a` 是被读的那个槽
        Op::CheckType
        | Op::CheckNotNone
        | Op::JumpIf
        | Op::JumpIfNot
        | Op::Return
        | Op::Panic
        | Op::StoreGlobal
        | Op::CheckLayout => (vec![a], Vec::new()),

        // 原地改：哪个字段是容器、哪个是值不写死，全按读处理，一个都不标写
        Op::ArraySet
        | Op::DictSet
        | Op::DictEntry
        | Op::SetFieldDyn
        | Op::ArrayPush
        | Op::InitField => (vec![a, b, c], Vec::new()),

        // 写字段：`c` 是字段下标（常量），**不是槽** —— 只有对象 `a` 和值 `b` 要活。
        // 和 `SetFieldDyn` 不一样：那条把名字放在 `aux`、`c` 恒 0，所以能混进
        // 上面那组；这条把下标放在 `c`，混进去就会当成槽号读。
        Op::StoreField => (vec![a, b], Vec::new()),

        // 调用窗口：结果写 `a`，实参从 `a+1` 起连续 `argc` 个
        Op::Call | Op::CallAsync | Op::CallDyn | Op::CallMethodDyn => {
            let argc = i.b as u16;
            let mut reads: Vec<u16> = (1..=argc).map(|k| a.saturating_add(k)).collect();
            if matches!(i.op, Op::CallDyn) {
                // 被调值也在槽 `c`
                reads.push(c);
            }
            (reads, vec![a])
        }
    }
}

/// 指令 `ip` 之后可能是哪几条（跳转的目标 + 顺延）。
fn succ(code: &[Instr], ip: usize) -> Vec<usize> {
    let n = code.len();
    let i = &code[ip];
    let mut v = Vec::new();
    match i.op {
        Op::Jump => {
            let t = (ip as i64 + 1 + i.rel() as i64) as usize;
            if t < n {
                v.push(t);
            }
        }
        Op::JumpIf | Op::JumpIfNot => {
            let t = (ip as i64 + 1 + i.rel() as i64) as usize;
            if t < n {
                v.push(t);
            }
            if ip + 1 < n {
                v.push(ip + 1);
            }
        }
        // 走到头就没了
        Op::Return | Op::ReturnNone | Op::Panic => {}
        _ => {
            if ip + 1 < n {
                v.push(ip + 1);
            }
        }
    }
    v
}

/// 反向数据流：每条指令**入口处**哪些槽还活着。
///
/// 抽成"只吃 `code` + 槽数"的纯函数，是为了能脱离 `Function` 单测 ——
/// 这张表一旦算错，恢复出来的局部变量就是 `None`，而且不会报错。
pub fn live_in(code: &[Instr], n_slots: usize) -> Vec<Vec<bool>> {
    let n = code.len();
    let mut live = vec![vec![false; n_slots]; n];
    if n == 0 || n_slots == 0 {
        return live;
    }
    loop {
        let mut changed = false;
        for ip in (0..n).rev() {
            // 出口活跃 = 所有后继入口活跃的并集
            let mut out = vec![false; n_slots];
            for s in succ(code, ip) {
                for (k, v) in live[s].iter().enumerate() {
                    if *v {
                        out[k] = true;
                    }
                }
            }
            // 入口活跃 = 读 ∪ (出口活跃 - 写)
            let (reads, writes) = access(&code[ip]);
            for w in writes {
                let w = w as usize;
                if w < n_slots {
                    out[w] = false;
                }
            }
            for r in reads {
                let r = r as usize;
                if r < n_slots {
                    out[r] = true;
                }
            }
            if out != live[ip] {
                live[ip] = out;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    live
}

/// 一个函数的全部挂起点，按 `ip` 升序、`state` 从 0 连号。
///
/// 没有 `Op::Await` 的函数返回空 —— 调用方据此判断"这个函数能不能被挂起"，
/// 不需要函数上额外的 `is_async` 标记（那会给 `.ruab` 加字节、升格式版本）。
pub fn suspend_points(f: &Function) -> Vec<SuspendPoint> {
    if !f.code.iter().any(|i| matches!(i.op, Op::Await)) {
        return Vec::new();
    }
    let live = live_in(&f.code, f.frame_slots as usize);
    let mut pts = Vec::new();
    for (ip, i) in f.code.iter().enumerate() {
        if !matches!(i.op, Op::Await) {
            continue;
        }
        let slots: Vec<u16> = live[ip]
            .iter()
            .enumerate()
            .filter(|(_, v)| **v)
            .map(|(k, _)| k as u16)
            .collect();
        pts.push(SuspendPoint {
            ip: ip as u32,
            state: pts.len() as u32,
            live: slots,
        });
    }
    pts
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(v: Vec<Instr>) -> Vec<Instr> {
        v
    }

    #[test]
    fn call_marks_arguments_live() {
        // Call r2 argc=2 → 实参是 r3 r4，结果写 r2
        let i = Instr::new(Op::Call, 2, 2, 0, 7);
        let (reads, writes) = access(&i);
        assert_eq!(reads, vec![3, 4]);
        assert_eq!(writes, vec![2]);
    }

    #[test]
    fn await_reads_source_writes_target() {
        let i = Instr::new(Op::Await, 5, 6, 0, 0);
        let (reads, writes) = access(&i);
        assert_eq!(reads, vec![6]);
        assert_eq!(writes, vec![5]);
    }

    #[test]
    fn in_place_ops_never_report_writes() {
        // `ArraySet` / `InitField` 这类原地改的：宁可全当读，也不许标写 ——
        // 标错一个写，恢复时那个容器就变成 None。
        for op in [Op::ArraySet, Op::DictSet, Op::InitField, Op::ArrayPush] {
            let i = Instr::new(op, 1, 2, 3, 0);
            let (_, writes) = access(&i);
            assert!(writes.is_empty(), "{op:?} should not report a write");
        }
    }

    #[test]
    fn local_used_after_await_is_live_at_it() {
        // r0 = 1
        // r1 = 2           ← 只在 await 之前用，之后不再用
        // await r2, r3     ← 挂起点：r2 是结果槽，r3 是被等的
        // r4 = r0 + r2     ← r0 / r2 在这里被读
        // return r4
        let c = code(vec![
            Instr::new(Op::LoadConst, 0, 0, 0, 0),
            Instr::new(Op::LoadConst, 1, 0, 0, 1),
            Instr::new(Op::Await, 2, 3, 0, 0),
            Instr::new(Op::Add, 4, 0, 2, 0),
            Instr::new(Op::Return, 4, 0, 0, 0),
        ]);
        let live = live_in(&c, 8);
        let at_await = &live[2];
        assert!(at_await[3], "the awaited value must stay live");
        assert!(at_await[0], "locals still used after the await must stay live");
        assert!(
            !at_await[2],
            "the result slot needs no save: re-running this `Await` after wake writes it"
        );
        assert!(!at_await[1], "a local nobody uses after the await should not stay live");
    }

    #[test]
    fn branch_both_sides_contribute() {
        // JumpIf r0 -> 4
        // r1 = 1
        // ...
        // 4: return r1
        // 两条路都要用 r1 之外的各自变量时，活跃集合是并集。
        let c = code(vec![
            Instr::new(Op::JumpIf, 0, 0, 0, 3), // ip0 -> ip4
            Instr::new(Op::Move, 1, 0, 0, 0),   // ip1
            Instr::new(Op::Jump, 0, 0, 0, 1),   // ip2 -> ip4
            Instr::new(Op::ReturnNone, 0, 0, 0, 0), // ip3
            Instr::new(Op::Return, 1, 0, 0, 0), // ip4
        ]);
        let live = live_in(&c, 4);
        // Move 之后：r1 要一路活到 ip4 的 return；r0 已经没人读了
        assert!(live[2][1], "r1 must live past the jump");
        assert!(!live[2][0], "r0 is not read after the Move");
    }
}
