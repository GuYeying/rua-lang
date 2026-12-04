//! 寄存器式解释器。
//!
//! 两条刻意约束（设计文档 §0、§8.3）：
//! 1. 帧在虚拟值栈上紧邻排列，且**可整体 memcpy** —— 给 v2 的 async / generator 留门。
//! 2. 新帧 `argc..frame_slots` 必须清零为 `None`，否则 GC 会扫到上一帧残留的 `GcRef`。
//!
//! M2 的范围：主循环、调用约定、算术 / 比较 / 分支 / 数组 / 字符串 / `print`。
//! 还没有的：GC（对象只增不减）、描述符与方法分派、错误栈回填、热重载。

use std::collections::HashMap;
use std::sync::Arc;

use rua_bytecode::builtin::decode_callee;
use rua_bytecode::{Builtin, Const, Function, Op, Unit};
use rua_core::arena::Arena;
use rua_core::descriptor::ClassDescriptor;
use rua_core::dict::Dict;
use rua_core::span::SymbolId;
use rua_core::{ErrorKind, FuncRef, GcRef, Kind, RuaError, Span, Value};

/// 初始 GC 阈值。小脚本一次都触发不了，长跑脚本大约每 4096 次分配扫一次。
const DEFAULT_GC_THRESHOLD: usize = 4096;

/// 一个脚本对象。
///
/// 字段按 descriptor 的顺序排，名字不存：取字段就是"在 `desc.fields` 里找一个
/// 相等 `SymbolId` 的下标"，struct 字段通常个位数，线性扫比哈希快。
///
/// `desc` 是 `&'static`：descriptor 进程级，模块卸载也不释放（§6.5）。
struct Object {
    desc: &'static ClassDescriptor,
    /// 类型名（含模块前缀）。存一份是为了 `print` 不必回头找 `Unit`。
    name: &'static str,
    fields: Vec<Value>,
}

/// 一个活动帧。`base` 是本帧 `r0` 在值栈上的绝对下标。
#[derive(Clone, Copy, Debug)]
struct Frame {
    func: usize,
    base: u32,
    ret_ip: u32,
    ret_slot: u32,
}

/// 虚拟机。
///
/// 一个 `Vm` 独占一份堆（字符串 / 数组 arena），**不共享**：`Unit` 可以共享，
/// 堆不行 —— 共享堆就要跨线程 RC，那是 v2 的事。
pub struct Vm {
    stack: Vec<Value>,
    frames: Vec<Frame>,
    /// 字符串。用 `String` 而不是 `Arc<str>`：单线程 VM 里没有任何地方共享
    /// 一份字符串，而 `Arc<str>` 每次构造都要**多分配一次**（它需要前置的
    /// 引用计数块，不能直接接管一个 `String` 的缓冲）。脚本里 `to_string`
    /// 和拼接是热路径，这一次分配在基准里能占到一半时间。
    strings: Arena<String>,
    /// 同一段文本只进 arena 一次。
    ///
    /// **按内容去重，不能按常量下标**：`Const::Str` 的索引是函数内局部的，
    /// 两个函数的 `#3` 是两段不同的文本。
    interned: HashMap<String, GcRef>,
    arrays: Arena<Vec<Value>>,
    objects: Arena<Object>,
    /// 字典。`Dict` 自己不复制字符串，比较键时通过 [`Strings`] 回查
    /// `strings` 里的原文 —— 所以这两个字段的借用是分开的。
    dicts: Arena<Dict>,

    // ── GC（M3：标记-清除）──
    /// 上次回收之后又分配了多少个对象。
    alloc_since_gc: usize,
    /// 到多少就扫一次。回收后按存活数自适应上调。
    gc_threshold: usize,
    /// 累计回收轮数，测试和 bench 用。
    gc_runs: u64,
    /// 到了阈值、等下一个指令边界再扫。
    gc_pending: bool,
    steps: u64,
}

impl Vm {
    pub fn new() -> Self {
        Self {
            stack: Vec::with_capacity(64),
            frames: Vec::with_capacity(16),
            strings: Arena::new(),
            interned: HashMap::new(),
            arrays: Arena::new(),
            objects: Arena::new(),
            dicts: Arena::new(),
            alloc_since_gc: 0,
            gc_threshold: DEFAULT_GC_THRESHOLD,
            gc_runs: 0,
            gc_pending: false,
            steps: 0,
        }
    }

    pub fn with_capacity(stack: usize) -> Self {
        let mut vm = Self::new();
        vm.stack.reserve_exact(stack);
        vm
    }

    /// 已执行的指令数（诊断 / 基准用）。
    pub fn steps(&self) -> u64 {
        self.steps
    }

    /// 各 arena 的存活数：`(字符串, 数组, 对象, 字典)`。
    pub fn heap_stats(&self) -> (usize, usize, usize, usize) {
        (
            self.strings.len(),
            self.arrays.len(),
            self.objects.len(),
            self.dicts.len(),
        )
    }

    /// 已回收几轮。测试用它断言"确实扫过"。
    pub fn gc_runs(&self) -> u64 {
        self.gc_runs
    }

    /// 立刻扫一次。
    ///
    /// **标记-清除**，不是引用计数：从 `stack` 和字面量去重表出发标可达，
    /// 然后四个 arena 各自清掉没标到的。选它而不是 RC 的理由见设计文档 §7.3 ——
    /// 这里只有一句话：RC 每步指令都要加减，而这个 VM 的瓶颈恰恰是"每条指令
    /// 多少钱"；标记-清除把成本集中在一次扫描里，摊还下来更便宜，而且**环
    /// 天然能回收**（不需要 CPython 那套减法算法）。
    pub fn collect(&mut self) {
        self.gc_runs += 1;

        let mut m_str = vec![false; self.strings.slots()];
        let mut m_arr = vec![false; self.arrays.slots()];
        let mut m_obj = vec![false; self.objects.slots()];
        let mut m_dic = vec![false; self.dicts.slots()];

        // 根：整个寄存器栈（含已死帧留下的槽，保守但安全 —— 只会少收，
        // 不会误收），加上字面量去重表（那些字符串永远活着，否则下次加载
        // 同一个字面量会拿到失效引用）。
        let mut work: Vec<Value> = Vec::with_capacity(self.stack.len() + 32);
        work.extend(self.stack.iter().cloned());
        for r in self.interned.values() {
            if let Some(b) = m_str.get_mut(r.index() as usize) {
                *b = true;
            }
        }

        while let Some(v) = work.pop() {
            match v {
                Value::Str(r) => {
                    if let Some(b) = m_str.get_mut(r.index() as usize) {
                        *b = true;
                    }
                }
                Value::Array(r) => {
                    if let Some(b) = m_arr.get_mut(r.index() as usize) {
                        if !*b {
                            *b = true;
                            if let Some(items) = self.arrays.get(r) {
                                work.extend(items.iter().cloned());
                            }
                        }
                    }
                }
                Value::Object(r) => {
                    if let Some(b) = m_obj.get_mut(r.index() as usize) {
                        if !*b {
                            *b = true;
                            if let Some(o) = self.objects.get(r) {
                                work.extend(o.fields.iter().cloned());
                            }
                        }
                    }
                }
                Value::Dict(r) => {
                    if let Some(b) = m_dic.get_mut(r.index() as usize) {
                        if !*b {
                            *b = true;
                            if let Some(d) = self.dicts.get(r) {
                                for (k, val) in d.iter() {
                                    work.push(k.clone());
                                    work.push(val.clone());
                                }
                            }
                        }
                    }
                }
                // `Future` 的 arena 还没实现（async 留给后面）。现在没有任何
                // 代码能造出这个值，真造出来了也只会漏标，不会误删。
                _ => {}
            }
        }

        // 清除：先收集再删，避免边遍历边改。
        let dead: Vec<GcRef> = self
            .strings
            .iter_ids()
            .filter(|r| !m_str[r.index() as usize])
            .collect();
        for r in dead {
            self.strings.remove(r);
        }
        let dead: Vec<GcRef> = self
            .arrays
            .iter_ids()
            .filter(|r| !m_arr[r.index() as usize])
            .collect();
        for r in dead {
            self.arrays.remove(r);
        }
        let dead: Vec<GcRef> = self
            .objects
            .iter_ids()
            .filter(|r| !m_obj[r.index() as usize])
            .collect();
        for r in dead {
            self.objects.remove(r);
        }
        let dead: Vec<GcRef> = self
            .dicts
            .iter_ids()
            .filter(|r| !m_dic[r.index() as usize])
            .collect();
        for r in dead {
            self.dicts.remove(r);
        }

        // 阈值自适应。注意用**槽位数**而不是存活数：`Arena` 的槽只增不减
        // （空洞留给 free list 复用），如果一次峰值之后剩下很少的活对象，
        // 按存活数定阈值会导致"几千次分配就扫一遍巨大的位图"。按槽位数定，
        // 扫描成本就与"每次分配"成正比地摊平了。
        self.gc_pending = false;
        self.alloc_since_gc = 0;
        let live = self.strings.len() + self.arrays.len() + self.objects.len() + self.dicts.len();
        let slots = self.strings.slots()
            + self.arrays.slots()
            + self.objects.slots()
            + self.dicts.slots();
        self.gc_threshold = slots.max(DEFAULT_GC_THRESHOLD);
        let _ = live;
    }

    /// 分配计数 + 触发检查。
    ///
    /// 只置 `gc_pending`，真正的扫描推迟到下一条指令之前 —— 见主循环里的
    /// 安全点注释。阈值是自适应的：一次回收之后设成"存活数 × 2"，
    /// 堆越大扫得越稀，摊还成本才稳定。
    fn tick(&mut self) {
        self.alloc_since_gc += 1;
        if self.alloc_since_gc >= self.gc_threshold {
            self.gc_pending = true;
        }
    }

    // ---- 四个分配入口：所有 `insert` 都必须走这里，否则计数器会漏 ----

    fn alloc_str(&mut self, s: &str) -> GcRef {
        self.alloc_owned(String::from(s))
    }

    /// 接管一个已有的 `String`，**不再拷贝**。`ToString` 与拼接都走这里 ——
    /// 它们手里的 `String` 是刚造出来的，复制一遍纯属浪费。
    fn alloc_owned(&mut self, s: String) -> GcRef {
        let r = self.strings.insert(s);
        self.tick();
        r
    }

    fn alloc_array(&mut self, items: Vec<Value>) -> GcRef {
        let r = self.arrays.insert(items);
        self.tick();
        r
    }

    fn alloc_object(&mut self, obj: Object) -> GcRef {
        let r = self.objects.insert(obj);
        self.tick();
        r
    }

    fn alloc_dict(&mut self, d: Dict) -> GcRef {
        let r = self.dicts.insert(d);
        self.tick();
        r
    }

    /// 把一个值渲染成 `Display` 文本。宿主打印结果、测试断言都用它。
    pub fn display_value(&self, v: &Value) -> String {
        self.display(v)
    }

    /// 按名字找函数下标。
    pub fn find(unit: &Unit, name: &str) -> Option<usize> {
        unit.functions.iter().position(|f| f.name == name)
    }

    /// 跑一个函数，返回它的返回值。
    pub fn run(
        &mut self,
        unit: &Unit,
        func: usize,
        args: Vec<Value>,
    ) -> Result<Value, RuaError> {
        let Some(entry) = unit.functions.get(func) else {
            return Err(RuaError::new(
                ErrorKind::Arity,
                format!("函数下标 {func} 不存在"),
                Span::empty(),
            ));
        };
        if args.len() != entry.params as usize {
            return Err(RuaError::new(
                ErrorKind::Arity,
                format!(
                    "`{}` 需要 {} 个参数，实际传了 {} 个",
                    entry.name,
                    entry.params,
                    args.len()
                ),
                Span::empty(),
            ));
        }

        // 栈底留一格：入口帧的返回值写回 `stack[0]`
        self.stack.clear();
        self.stack.push(Value::None);
        self.frames.clear();
        self.ensure(entry.frame_slots as usize + 1);
        self.frames.push(Frame {
            func,
            base: 0,
            ret_ip: 0,
            ret_slot: 0,
        });
        // 参数落在 r0..argc，其余清零（约束 2）
        for (i, v) in args.into_iter().enumerate() {
            self.stack[i] = v;
        }
        for slot in entry.params as usize..entry.frame_slots as usize {
            self.stack[slot] = Value::None;
        }

        self.execute(unit)
    }

    /// 便捷入口：按名字调用，只接受无参函数。
    pub fn call(&mut self, unit: &Unit, name: &str) -> Result<Value, RuaError> {
        let idx = Self::find(unit, name).ok_or_else(|| {
            RuaError::new(
                ErrorKind::Arity,
                format!("找不到入口函数 `{name}`"),
                Span::empty(),
            )
        })?;
        self.run(unit, idx, Vec::new())
    }

    fn ensure(&mut self, slots: usize) {
        if self.stack.len() < slots {
            self.stack.resize(slots, Value::None);
        }
    }

    // ------------------------------------------------------------ 主循环

    fn execute(&mut self, unit: &Unit) -> Result<Value, RuaError> {
        let mut func: Arc<Function> = Arc::clone(&unit.functions[self.frames[0].func]);
        let mut ip: usize = 0;

        loop {
            // GC 安全点：只在两条指令之间扫。分配点是"对象进了 arena、还没
            // 写回栈槽"的半成品状态，在那里扫会把刚分配的对象当成垃圾。
            if self.gc_pending {
                self.collect();
            }
            let frame_base = self.frames.last().expect("至少一帧").base as usize;
            let instr = match func.code.get(ip) {
                Some(i) => *i,
                // 走到末尾没有 return：当作返回 None（编译器总会补 Return，这里是保险）
                None => {
                    if let Some(v) = self.unwind(unit, Value::None, &mut func, &mut ip)? {
                        return Ok(v);
                    }
                    continue;
                }
            };
            self.steps += 1;
            ip += 1;

            let a = instr.a as usize;
            let b = instr.b as usize;
            let c = instr.c as usize;
            let aux = instr.aux;

            macro_rules! r {
                ($i:expr) => {
                    frame_base + $i
                };
            }

            match instr.op {
                Op::Nop | Op::GcCheck => {}

                // 主动中止：把 `stack[a]` 里的字符串当错误消息抛出去。
                //
                // 目前唯一的产生者是 `as`（ADR-012）—— 类型断言失败。
                // 它不走 `Result`，因为"这个值不是这个类型"是**程序写错了**，
                // 不是可恢复的运行时状况，和除零同类。
                //
                // 取消息这一步抽成 `#[inline(never)]`：主循环的代码体积是性能项，
                // 而这条指令在正常路径上一次都不执行。
                Op::Panic => {
                    let msg = self.panic_message(r!(a));
                    return Err(self.err(&func, ip, ErrorKind::UserError, msg));
                }

                Op::LoadConst => {
                    let v = self.const_value(&func, aux)?;
                    self.stack[r!(a)] = v;
                }
                Op::LoadNone => self.stack[r!(a)] = Value::None,
                Op::LoadBool => self.stack[r!(a)] = Value::Bool(b != 0),
                Op::Move => self.stack[r!(a)] = self.stack[r!(b)].clone(),

                Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Rem => {
                    let lhs = self.stack[r!(b)].clone();
                    let rhs = self.stack[r!(c)].clone();
                    let v = self.arith(instr.op, &lhs, &rhs, &func, ip)?;
                    self.stack[r!(a)] = v;
                }
                Op::Neg => {
                    let v = match &self.stack[r!(b)] {
                        Value::Int(i) => Value::Int(i.wrapping_neg()),
                        Value::Float(f) => Value::Float(-f),
                        _ => {
                            return Err(self.err(
                                &func,
                                ip,
                                ErrorKind::TypeMismatch,
                                "一元 `-` 需要数字",
                            ))
                        }
                    };
                    self.stack[r!(a)] = v;
                }
                Op::Not => {
                    let v = match &self.stack[r!(b)] {
                        Value::Bool(x) => Value::Bool(!x),
                        _ => {
                            return Err(
                                self.err(&func, ip, ErrorKind::TypeMismatch, "`!` 需要 bool")
                            )
                        }
                    };
                    self.stack[r!(a)] = v;
                }

                Op::Eq | Op::Ne | Op::Lt | Op::Le | Op::Gt | Op::Ge => {
                    let lhs = self.stack[r!(b)].clone();
                    let rhs = self.stack[r!(c)].clone();
                    let v = self.compare(instr.op, &lhs, &rhs, &func, ip)?;
                    self.stack[r!(a)] = Value::Bool(v);
                }

                Op::ToInt => {
                    self.stack[r!(a)] = self.to_int(r!(b), &func, ip)?;
                }
                Op::ToFloat => {
                    self.stack[r!(a)] = self.to_float(r!(b), &func, ip)?;
                }

                Op::ToString => {
                    let text = self.display(&self.stack[r!(b)]);
                    let r = self.alloc_owned(text);
                    self.stack[r!(a)] = Value::Str(r);
                }

                Op::IsType => {
                    self.op_is_type(r!(a), r!(b), aux);
                }

                Op::Jump => {
                    ip = (ip as i64 + instr.rel() as i64) as usize;
                }
                Op::JumpIf | Op::JumpIfNot => {
                    let v = &self.stack[r!(a)];
                    let take = match v {
                        Value::Bool(x) => *x,
                        _ => {
                            return Err(self.err(
                                &func,
                                ip,
                                ErrorKind::TypeMismatch,
                                "分支条件必须是 bool（Rua 没有 truthiness）",
                            ))
                        }
                    };
                    if take == (instr.op == Op::JumpIf) {
                        ip = (ip as i64 + instr.rel() as i64) as usize;
                    }
                }

                Op::Return => {
                    let v = self.stack[r!(a)].clone();
                    if let Some(out) = self.unwind(unit, v, &mut func, &mut ip)? {
                        return Ok(out);
                    }
                }
                Op::ReturnNone => {
                    if let Some(out) = self.unwind(unit, Value::None, &mut func, &mut ip)? {
                        return Ok(out);
                    }
                }

                // `?`（ADR-007 §5）：Result 失败上抛、None 上抛、普通值透传。
                //
                // 逻辑抽到 `#[inline(never)]` 的函数里：它几乎不在热路径上，
                // 留在主循环里会把解释器的代码撑大、挤掉分派热点。
                Op::TryPropagate => {
                    if let Some(out) =
                        self.try_propagate(unit, r!(a), r!(b), &mut func, &mut ip)?
                    {
                        return Ok(out);
                    }
                }

                Op::Call => {
                    let (is_builtin, idx) = decode_callee(aux);
                    let argc = b;
                    if is_builtin {
                        let Some(bi) = Builtin::from_index(idx) else {
                            return Err(self.err(
                                &func,
                                ip,
                                ErrorKind::HostError,
                                "未知的内建函数编号",
                            ));
                        };
                        let v = self.call_builtin(unit, bi, frame_base + a + 1, argc, &func, ip)?;
                        self.stack[r!(a)] = v;
                        continue;
                    }

                    let Some(callee) = unit.functions.get(idx as usize) else {
                        return Err(self.err(
                            &func,
                            ip,
                            ErrorKind::Arity,
                            "调用目标不在函数表里",
                        ));
                    };
                    // 被调帧的 r0 = 调用者的窗口起点（调用约定第 1 步）
                    let new_base = (frame_base + a + 1) as u32;
                    self.ensure(new_base as usize + callee.frame_slots as usize);
                    for slot in (new_base as usize + argc)..(new_base as usize + callee.frame_slots as usize)
                    {
                        self.stack[slot] = Value::None;
                    }
                    self.frames.push(Frame {
                        func: idx as usize,
                        base: new_base,
                        ret_ip: ip as u32,
                        ret_slot: (frame_base + a) as u32,
                    });
                    func = Arc::clone(callee);
                    ip = 0;
                }

                Op::CallDyn => {
                    self.op_call_dyn(unit, r!(a), b, r!(c), &mut func, &mut ip)?;
                }

                Op::CallMethodDyn => {
                    // 接收者在 `a+1`（就是 arg0），按它的 descriptor 找方法名。
                    // 找不到就是"这个类型没有这个方法"，不是"类型推错了" —— 后者
                    // 编译期就该拦住，到这里说明是动态值。
                    let argc = b;
                    let name = SymbolId(aux);
                    // 数组没有 descriptor，方法按名字查 VM 里的内建表。
                    // 这条分支只认 array；其他类型接着走对象路径。
                    if matches!(self.stack[r!(a + 1)], Value::Array(_)) {
                        // `argc` 含接收者，传给方法表的是"显式参数个数"
                        let v = self.array_method(frame_base, a, argc - 1, name, unit, &func, ip)?;
                        self.stack[r!(a)] = v;
                        continue;
                    }
                    if matches!(self.stack[r!(a + 1)], Value::Dict(_)) {
                        let v = self.dict_method(frame_base, a, argc - 1, name, unit, &func, ip)?;
                        self.stack[r!(a)] = v;
                        continue;
                    }
                    let Value::Object(r) = self.stack[r!(a + 1)].clone() else {
                        return Err(self.err(
                            &func,
                            ip,
                            ErrorKind::TypeMismatch,
                            format!(
                                "`{}` 的接收者不是对象（动态分派只认 struct 实例）",
                                unit.symbol(name)
                            ),
                        ));
                    };
                    let Some(obj) = self.objects.get(r) else {
                        return Err(self.err(&func, ip, ErrorKind::HostError, "对象引用已失效"));
                    };
                    let (owner, target) = (obj.name, obj.desc);
                    let found = target
                        .methods
                        .iter()
                        .find(|m| m.name == name && m.has_self);
                    let Some(md) = found else {
                        return Err(self.err(
                            &func,
                            ip,
                            ErrorKind::FieldNotFound,
                            format!("`{owner}` 没有方法 `{}`", unit.symbol(name)),
                        ));
                    };
                    let idx = md.func.0;
                    let Some(callee) = unit.functions.get(idx as usize) else {
                        return Err(self.err(
                            &func,
                            ip,
                            ErrorKind::Arity,
                            "方法目标不在函数表里",
                        ));
                    };
                    if argc as usize != callee.params as usize {
                        return Err(self.err(
                            &func,
                            ip,
                            ErrorKind::Arity,
                            format!(
                                "`{}::{}(..)` 需要 {argc} 个参数，实际 {} 个",
                                owner, callee.name, callee.params
                            ),
                        ));
                    }
                    let new_base = (frame_base + a + 1) as u32;
                    self.ensure(new_base as usize + callee.frame_slots as usize);
                    for slot in (new_base as usize + argc)
                        ..(new_base as usize + callee.frame_slots as usize)
                    {
                        self.stack[slot] = Value::None;
                    }
                    let callee = Arc::clone(callee);
                    self.frames.push(Frame {
                        func: idx as usize,
                        base: new_base,
                        ret_ip: ip as u32,
                        ret_slot: (frame_base + a) as u32,
                    });
                    func = callee;
                    ip = 0;
                }

                Op::NewArray => {
                    let cap = b;
                    let r = self.alloc_array(Vec::with_capacity(cap));
                    self.stack[r!(a)] = Value::Array(r);
                }
                Op::ArrayPush => {
                    let arr = self.stack[r!(a)].clone();
                    let v = self.stack[r!(b)].clone();
                    let Value::Array(r) = arr else {
                        return Err(self.err(&func, ip, ErrorKind::TypeMismatch, "取值需要 array"));
                    };
                    match self.arrays.get_mut(r) {
                        Some(vec) => vec.push(v),
                        None => {
                            return Err(self.err(&func, ip, ErrorKind::HostError, "array 引用已失效"))
                        }
                    }
                }
                Op::ArrayLen => {
                    let n = match self.stack[r!(b)] {
                        Value::Array(r) => self.arrays.get(r).map(|v| v.len()).unwrap_or(0),
                        _ => return Err(self.err(&func, ip, ErrorKind::TypeMismatch, "`len` 需要 array")),
                    };
                    self.stack[r!(a)] = Value::Int(n as i64);
                }
                Op::ConcatN => {
                    // 两遍扫描，不建临时 Vec：段数少，但每轮都分配一个 Vec
                    // 就把省下的钱又花回去了。第一遍把非字符串段就地换成字符串
                    // 并累计长度，第二遍按精确容量一次分配。
                    let base = r!(b);
                    let n = c;
                    let mut total = 0usize;
                    for k in 0..n {
                        let v = self.stack[base + k].clone();
                        match v {
                            Value::Str(g) => {
                                total += self.strings.get(g).map(|s| s.len()).unwrap_or(0);
                            }
                            other => {
                                let text = self.display(&other);
                                total += text.len();
                                let g = self.alloc_owned(text);
                                self.stack[base + k] = Value::Str(g);
                            }
                        }
                    }
                    let mut out = String::with_capacity(total);
                    for k in 0..n {
                        if let Value::Str(g) = self.stack[base + k] {
                            if let Some(s) = self.strings.get(g) {
                                out.push_str(s);
                            }
                        }
                    }
                    let g = self.alloc_owned(out);
                    self.stack[r!(a)] = Value::Str(g);
                }
                Op::NewDict => {
                    let cap = b as usize;
                    let r = self.alloc_dict(Dict::with_capacity(cap));
                    self.stack[r!(a)] = Value::Dict(r);
                }
                Op::DictLen => {
                    let n = match self.stack[r!(b)] {
                        Value::Dict(r) => self.dicts.get(r).map(|d| d.len()).unwrap_or(0),
                        _ => {
                            return Err(self.err(
                                &func,
                                ip,
                                ErrorKind::TypeMismatch,
                                "`len` 需要 dict",
                            ))
                        }
                    };
                    self.stack[r!(a)] = Value::Int(n as i64);
                }
                Op::DictGet => {
                    let d = self.stack[r!(b)].clone();
                    let k = self.stack[r!(c)].clone();
                    let Value::Dict(r) = d else {
                        return Err(self.err(
                            &func,
                            ip,
                            ErrorKind::TypeMismatch,
                            "下标取值需要 dict",
                        ));
                    };
                    let st = Strings(&self.strings);
                    let got = match self.dicts.get(r) {
                        Some(dict) => dict.get(&st, &k).cloned(),
                        None => {
                            return Err(self.err(
                                &func,
                                ip,
                                ErrorKind::HostError,
                                "dict 引用已失效",
                            ))
                        }
                    };
                    // 缺键读返回 `None`，不报错（§5.4）；要区分"没有"和"存了 None"
                    // 用 `dict.has(k)`。
                    self.stack[r!(a)] = got.unwrap_or(Value::None);
                }
                Op::DictSet => {
                    let d = self.stack[r!(a)].clone();
                    let k = self.stack[r!(b)].clone();
                    let v = self.stack[r!(c)].clone();
                    let Value::Dict(r) = d else {
                        return Err(self.err(
                            &func,
                            ip,
                            ErrorKind::TypeMismatch,
                            "下标赋值需要 dict",
                        ));
                    };
                    // 借用必须先结束再调 `self.err`：`st` 借 `strings`，
                    // `get_mut` 借 `dicts`，两个不同字段可以同时借。
                    let res = {
                        let st = Strings(&self.strings);
                        match self.dicts.get_mut(r) {
                            Some(dict) => Some(dict.insert(&st, k, v)),
                            None => None,
                        }
                    };
                    match res {
                        None => {
                            return Err(self.err(
                                &func,
                                ip,
                                ErrorKind::HostError,
                                "dict 引用已失效",
                            ))
                        }
                        Some(Ok(_)) => {}
                        Some(Err(_)) => {
                            return Err(self.err(
                                &func,
                                ip,
                                ErrorKind::TypeMismatch,
                                "字典的键只能是 None / bool / int / string（§5.4）",
                            ))
                        }
                    }
                }
                // 名字是 `ArrayGet`，语义是"下标取"：array 和 dict 共用。
                // 分成两条指令只会让主循环多一个分支，而这里本来就要 match 一次 tag。
                Op::ArrayGet => {
                    let container = self.stack[r!(b)].clone();
                    let idx = self.stack[r!(c)].clone();
                    match container {
                        Value::Array(r) => {
                            let Value::Int(i) = idx else {
                                return Err(self.err(
                                    &func,
                                    ip,
                                    ErrorKind::TypeMismatch,
                                    "数组下标必须是 int",
                                ));
                            };
                            let Some(vec) = self.arrays.get(r) else {
                                return Err(self.err(
                                    &func,
                                    ip,
                                    ErrorKind::HostError,
                                    "array 引用已失效",
                                ));
                            };
                            if i < 0 || i as usize >= vec.len() {
                                return Err(self.err(
                                    &func,
                                    ip,
                                    ErrorKind::IndexOutOfBounds,
                                    format!("下标 {i} 越界（长度 {}）", vec.len()),
                                ));
                            }
                            self.stack[r!(a)] = vec[i as usize].clone();
                        }
                        Value::Dict(r) => {
                            let st = Strings(&self.strings);
                            let got = match self.dicts.get(r) {
                                Some(d) => d.get(&st, &idx).cloned(),
                                None => {
                                    return Err(self.err(
                                        &func,
                                        ip,
                                        ErrorKind::HostError,
                                        "dict 引用已失效",
                                    ))
                                }
                            };
                            self.stack[r!(a)] = got.unwrap_or(Value::None);
                        }
                        _ => {
                            return Err(self.err(
                                &func,
                                ip,
                                ErrorKind::TypeMismatch,
                                "下标取值需要 array 或 dict",
                            ))
                        }
                    }
                }
                Op::ArraySet => {
                    let container = self.stack[r!(a)].clone();
                    let idx = self.stack[r!(b)].clone();
                    let v = self.stack[r!(c)].clone();
                    match container {
                        Value::Array(r) => {
                            let Value::Int(i) = idx else {
                                return Err(self.err(
                                    &func,
                                    ip,
                                    ErrorKind::TypeMismatch,
                                    "数组下标必须是 int",
                                ));
                            };
                            let len = self.arrays.get(r).map(|v| v.len()).unwrap_or(0);
                            if i < 0 || i as usize >= len {
                                return Err(self.err(
                                    &func,
                                    ip,
                                    ErrorKind::IndexOutOfBounds,
                                    format!("下标 {i} 越界（长度 {len}）"),
                                ));
                            }
                            if let Some(vec) = self.arrays.get_mut(r) {
                                vec[i as usize] = v;
                            }
                        }
                        Value::Dict(r) => {
                            let res = {
                                let st = Strings(&self.strings);
                                match self.dicts.get_mut(r) {
                                    Some(d) => Some(d.insert(&st, idx, v)),
                                    None => None,
                                }
                            };
                            match res {
                                None => {
                                    return Err(self.err(
                                        &func,
                                        ip,
                                        ErrorKind::HostError,
                                        "dict 引用已失效",
                                    ))
                                }
                                Some(Ok(_)) => {}
                                Some(Err(_)) => {
                                    return Err(self.err(
                                        &func,
                                        ip,
                                        ErrorKind::TypeMismatch,
                                        "字典的键只能是 None / bool / int / string（§5.4）",
                                    ))
                                }
                            }
                        }
                        _ => {
                            return Err(self.err(
                                &func,
                                ip,
                                ErrorKind::TypeMismatch,
                                "下标赋值需要 array 或 dict",
                            ))
                        }
                    }
                }

                Op::NewObject => {
                    let Some(desc) = unit.type_at(aux) else {
                        return Err(self.err(
                            &func,
                            ip,
                            ErrorKind::HostError,
                            "类型下标不在类型表里（Unit 与字节码不匹配）",
                        ));
                    };
                    let obj = Object {
                        desc,
                        name: unit.symbol(desc.name),
                        fields: vec![Value::None; desc.fields.len()],
                    };
                    let r = self.alloc_object(obj);
                    self.stack[r!(a)] = Value::Object(r);
                }
                Op::InitField => {
                    let (slot, value) = (r!(a), self.stack[r!(b)].clone());
                    let Value::Object(r) = self.stack[slot].clone() else {
                        return Err(self.err(&func, ip, ErrorKind::TypeMismatch, "字面量构造需要对象"));
                    };
                    let sym = SymbolId(aux);
                    let Some(obj) = self.objects.get_mut(r) else {
                        return Err(self.err(&func, ip, ErrorKind::HostError, "对象引用已失效"));
                    };
                    match obj.desc.fields.iter().position(|f| f.name == sym) {
                        Some(i) => obj.fields[i] = value,
                        None => {
                            let owner = obj.name;
                            return Err(self.err(
                                &func,
                                ip,
                                ErrorKind::FieldNotFound,
                                format!("`{owner}` 没有字段 `{}`", unit.symbol(sym)),
                            ));
                        }
                    }
                }
                Op::GetFieldDyn => {
                    let Value::Object(r) = self.stack[r!(b)].clone() else {
                        return Err(self.err(
                            &func,
                            ip,
                            ErrorKind::TypeMismatch,
                            "字段访问需要对象",
                        ));
                    };
                    let sym = SymbolId(aux);
                    let Some(obj) = self.objects.get(r) else {
                        return Err(self.err(&func, ip, ErrorKind::HostError, "对象引用已失效"));
                    };
                    match obj.desc.fields.iter().position(|f| f.name == sym) {
                        Some(i) => {
                            let v = obj.fields[i].clone();
                            self.stack[r!(a)] = v;
                        }
                        None => {
                            let owner = obj.name;
                            return Err(self.err(
                                &func,
                                ip,
                                ErrorKind::FieldNotFound,
                                format!("`{owner}` 没有字段 `{}`", unit.symbol(sym)),
                            ));
                        }
                    }
                }
                Op::SetFieldDyn => {
                    let Value::Object(r) = self.stack[r!(a)].clone() else {
                        return Err(self.err(
                            &func,
                            ip,
                            ErrorKind::TypeMismatch,
                            "字段赋值需要对象",
                        ));
                    };
                    let value = self.stack[r!(b)].clone();
                    let sym = SymbolId(aux);
                    let Some(obj) = self.objects.get_mut(r) else {
                        return Err(self.err(&func, ip, ErrorKind::HostError, "对象引用已失效"));
                    };
                    match obj.desc.fields.iter().position(|f| f.name == sym) {
                        Some(i) => obj.fields[i] = value,
                        None => {
                            let owner = obj.name;
                            return Err(self.err(
                                &func,
                                ip,
                                ErrorKind::FieldNotFound,
                                format!("`{owner}` 没有字段 `{}`", unit.symbol(sym)),
                            ));
                        }
                    }
                }

                other => {
                    return Err(self.err(
                        &func,
                        ip,
                        ErrorKind::HostError,
                        format!("指令 `{}` 尚未在 VM 中实现", other.mnemonic()),
                    ))
                }
            }
        }
    }

    /// 弹帧。栈空即整个调用结束（返回 `Some`），否则继续跑调用者（返回 `None`）。
    fn unwind(
        &mut self,
        unit: &Unit,
        value: Value,
        func: &mut Arc<Function>,
        ip: &mut usize,
    ) -> Result<Option<Value>, RuaError> {
        let frame = self.frames.pop().expect("至少一帧");
        if self.frames.is_empty() {
            return Ok(Some(value));
        }
        self.stack[frame.ret_slot as usize] = value;
        let caller = &self.frames[self.frames.len() - 1];
        *func = Arc::clone(&unit.functions[caller.func]);
        *ip = frame.ret_ip as usize;
        Ok(None)
    }

    /// `CallDyn`：被调值是槽 `c` 里的值，实参从 `a+1` 起连续摆放。
    ///
    /// 注意 `a` / `c` 传进来时**已经是绝对槽号**（主循环里的 `r!(..)` 加过
    /// `frame_base`），这里不要再加一次。
    ///
    /// 两种可调用物（ADR-008）：
    /// 1. `Value::Func` —— 普通函数值 / 无捕获匿名函数；
    /// 2. 带 `call` 方法的对象 —— "struct 存状态 + call 当函数"，
    ///    这是捕获闭包的等价物，且不需要任何闭包机制。
    ///
    /// `inline(never)`：主循环的代码体积是性能项，动态调用本来就走得不频繁，
    /// 没必要为了省一次调用把它塞回分派循环里。
    /// `IsType a, b, type_id`：`stack[b]` 是不是那个类型。**只回答是/不是，不抛错** ——
    /// `match` 的 struct 解构靠它判断"不命中"，而 `CheckType` 是会抛错的。
    /// 槽号传进来时已经是绝对的（主循环已加过 `frame_base`）。
    /// `Panic` 的消息：`stack[slot]` 是字符串就用它，否则给个兜底文案。
    /// 抽出来是为了不让这段（含一次 arena 查找）长在主循环里。
    #[inline(never)]
    fn panic_message(&self, slot: usize) -> String {
        match self.stack[slot] {
            Value::Str(s) => self.strings.get(s).cloned().unwrap_or_default(),
            _ => "断言失败".to_string(),
        }
    }

    #[inline(never)]
    fn op_is_type(&mut self, a: usize, b: usize, type_id: u32) {
        let ok = match self.stack[b] {
            Value::Object(g) => self
                .objects
                .get(g)
                .is_some_and(|o| o.desc.type_id.0 == type_id),
            // `0x105` 是 `number`（`Ty::type_id()` 的 `BUILTIN + 5`）。它现在是
            // **纯静态标注**：没有任何值带 `Kind::Number`（ADR-015），运行期只
            // 可能是 `Int` 或 `Float`，所以这里特判一次，下面那条公式不再适用。
            _ if type_id == 0x105 => matches!(self.stack[b], Value::Int(_) | Value::Float(_)),
            // 内建类型的编号住在 `0x100` 段（`0x101 + Kind as u32`，与
            // `Ty::type_id()` 同一套），用户类型的编号是 `Unit.types` 的下标
            // （从 0 起）。两段不重叠，`x as int` 才不会把某个 struct 认成整数。
            ref v => 0x101 + v.kind() as u32 == type_id,
        };
        self.stack[a] = Value::Bool(ok);
    }

    #[inline(never)]
    fn op_call_dyn(
        &mut self,
        unit: &Unit,
        a: usize,
        argc: usize,
        c: usize,
        func: &mut Arc<Function>,
        ip: &mut usize,
    ) -> Result<(), RuaError> {
        let callee_val = self.stack[c].clone();
        let (idx, want_args) = match callee_val {
            Value::Func(FuncRef(idx)) => (idx, argc),
            Value::Object(r) => {
                let Some(obj) = self.objects.get(r) else {
                    return Err(self.err(&func, *ip, ErrorKind::HostError, "对象引用已失效"));
                };
                let Some(m) = obj
                    .desc
                    .methods
                    .iter()
                    .find(|m| m.has_self && unit.symbol(m.name) == "call")
                else {
                    return Err(self.err(
                        &func,
                        *ip,
                        ErrorKind::TypeMismatch,
                        format!(
                            "`{}` 不可调用：没有带 self 的 `call` 方法",
                            unit.symbol(obj.desc.name)
                        ),
                    ));
                };
                // 实参整体后移一格，把 self 放到参数 0 —— 这是唯一的数据搬运
                let base = a + 1;
                self.ensure(base + argc + 1);
                for i in (0..argc).rev() {
                    self.stack[base + 1 + i] = self.stack[base + i].clone();
                }
                self.stack[base] = Value::Object(r);
                (m.func.0, argc + 1)
            }
            other => {
                return Err(self.err(
                    &func,
                    *ip,
                    ErrorKind::TypeMismatch,
                    format!("调用的不是函数（是 {:?}）", other.kind()),
                ));
            }
        };

        let Some(callee) = unit.functions.get(idx as usize) else {
            return Err(self.err(&func, *ip, ErrorKind::Arity, "动态调用的目标不在函数表里"));
        };
        if want_args != callee.params as usize {
            return Err(self.err(
                &func,
                *ip,
                ErrorKind::Arity,
                format!(
                    "`{}` 需要 {} 个参数，实际传了 {want_args}",
                    callee.name, callee.params
                ),
            ));
        }
        let new_base = (a + 1) as u32;
        self.ensure(new_base as usize + callee.frame_slots as usize);
        for slot in (new_base as usize + want_args)..(new_base as usize + callee.frame_slots as usize)
        {
            self.stack[slot] = Value::None;
        }
        let callee = Arc::clone(callee);
        self.frames.push(Frame {
            func: idx as usize,
            base: new_base,
            ret_ip: *ip as u32,
            ret_slot: a as u32,
        });
        *func = callee;
        *ip = 0;
        Ok(())
    }

    /// `?`：Result 失败上抛、None 上抛、普通值透传（ADR-007 §5）。
    ///
    /// Result 的表示是 `#{ ok: bool, value: any }` —— 零新 `Value` 变体、
    /// 零 descriptor、零 GC 改动。两次 `intern` 查找可以接受，因为这条指令
    /// 只出现在错误处理处，不在循环热路径上。
    ///
    /// `inline(never)`：它留在主循环里会把解释器撑大、挤掉分派热点。
    #[inline(never)]
    fn try_propagate(
        &mut self,
        unit: &Unit,
        dst: usize,
        src: usize,
        func: &mut Arc<Function>,
        ip: &mut usize,
    ) -> Result<Option<Value>, RuaError> {
        let v = self.stack[src].clone();
        match v {
            Value::None => self.unwind(unit, Value::None, func, ip),
            Value::Dict(r) => {
                let ok_key = self.intern("ok");
                let is_ok = {
                    let st = Strings(&self.strings);
                    self.dicts
                        .get(r)
                        .and_then(|d| d.get(&st, &Value::Str(ok_key)).cloned())
                };
                match is_ok {
                    Some(Value::Bool(false)) => self.unwind(unit, v, func, ip),
                    Some(Value::Bool(true)) => {
                        let val_key = self.intern("value");
                        let payload = {
                            let st = Strings(&self.strings);
                            self.dicts
                                .get(r)
                                .and_then(|d| d.get(&st, &Value::Str(val_key)).cloned())
                        };
                        self.stack[dst] = payload.unwrap_or(Value::None);
                        Ok(None)
                    }
                    // 不是 Result：当普通值透传，别误伤恰好有 `ok` 键的字典
                    _ => {
                        self.stack[dst] = Value::Dict(r);
                        Ok(None)
                    }
                }
            }
            other => {
                self.stack[dst] = other;
                Ok(None)
            }
        }
    }

    // ------------------------------------------------------------ 语义辅助

    /// `Op::ToInt`：数值转整数。`Float` 截断向零，`Int` 原样。
    ///
    /// `as i64` 在 Rust 里是 saturating：NaN → 0，超界钳到 i64 两端，不会 UB。
    /// 这不是"精度问题"，是**定义**——超出 i64 的浮点本来就没有整数表示。
    ///
    /// **必须 `#[inline(never)]`**：主循环体积是性能项（M3.6 两次实证，
    /// `TryPropagate` 内联 35→46 ms，`IsType` 内联 35→45 ms）。
    #[inline(never)]
    fn to_int(&self, src: usize, f: &Function, ip: usize) -> Result<Value, RuaError> {
        match &self.stack[src] {
            Value::Int(i) => Ok(Value::Int(*i)),
            Value::Float(x) => Ok(Value::Int(*x as i64)),
            other => Err(self.err(
                f,
                ip,
                ErrorKind::TypeMismatch,
                format!("`to_int` 需要数字，实际是 {:?}", other.kind()),
            )),
        }
    }

    /// `Op::ToFloat`：数值转浮点。`Int` 精确提升（i64 超出 f64 尾数时会丢低位，接受），
    /// `Float` 原样。
    #[inline(never)]
    fn to_float(&self, src: usize, f: &Function, ip: usize) -> Result<Value, RuaError> {
        match &self.stack[src] {
            Value::Float(x) => Ok(Value::Float(*x)),
            Value::Int(i) => Ok(Value::Float(*i as f64)),
            other => Err(self.err(
                f,
                ip,
                ErrorKind::TypeMismatch,
                format!("`to_float` 需要数字，实际是 {:?}", other.kind()),
            )),
        }
    }

    fn err(&self, f: &Function, ip: usize, kind: ErrorKind, msg: impl Into<String>) -> RuaError {
        let span = f
            .locate(ip.saturating_sub(1) as u32)
            .map(|(line, col)| Span::new(0, 0, line, col))
            .unwrap_or_else(Span::empty);
        RuaError::new(kind, msg, span)
    }

    fn const_value(&mut self, f: &Function, idx: u32) -> Result<Value, RuaError> {
        Ok(match f.consts.at(idx) {
            Const::None => Value::None,
            Const::Bool(v) => Value::Bool(v),
            Const::Int(v) => Value::Int(v),
            Const::Float(v) => Value::Float(v),
            Const::Str(s) => {
                let text = f.consts.str_at(s);
                let r = match self.interned.get(text) {
                    Some(r) => *r,
                    None => {
                        let r = self.alloc_str(text);
                        self.interned.insert(text.to_string(), r);
                        r
                    }
                };
                Value::Str(r)
            }
            Const::Func(i) => Value::Func(FuncRef(i)),
            Const::Type(t) => Value::Type(rua_core::TypeId(t)),
        })
    }

    fn intern(&mut self, s: &str) -> GcRef {
        self.alloc_str(s)
    }

    fn arith(
        &mut self,
        op: Op,
        lhs: &Value,
        rhs: &Value,
        f: &Function,
        ip: usize,
    ) -> Result<Value, RuaError> {
        use Value::{Float, Int};
        match (lhs, rhs) {
            (Int(x), Int(y)) => {
                let (x, y) = (*x, *y);
                let v = match op {
                    Op::Add => x.wrapping_add(y),
                    Op::Sub => x.wrapping_sub(y),
                    Op::Mul => x.wrapping_mul(y),
                    Op::Div => {
                        if y == 0 {
                            return Err(self.err(f, ip, ErrorKind::DivideByZero, "整数除零"));
                        }
                        x.wrapping_div(y)
                    }
                    Op::Rem => {
                        if y == 0 {
                            return Err(self.err(f, ip, ErrorKind::DivideByZero, "整数取余的除数为 0"));
                        }
                        x.wrapping_rem(y)
                    }
                    _ => unreachable!(),
                };
                Ok(Int(v))
            }
            (Int(_) | Float(_), Int(_) | Float(_)) => {
                let x = match lhs {
                    Int(v) => *v as f64,
                    Float(v) => *v,
                    _ => unreachable!(),
                };
                let y = match rhs {
                    Int(v) => *v as f64,
                    Float(v) => *v,
                    _ => unreachable!(),
                };
                let v = match op {
                    Op::Add => x + y,
                    Op::Sub => x - y,
                    Op::Mul => x * y,
                    Op::Div => x / y,
                    Op::Rem => x % y,
                    _ => unreachable!(),
                };
                Ok(Float(v))
            }
            (Value::Str(a), Value::Str(b)) if op == Op::Add => {
                // 之前是 `cloned()` 两份 + `format!` + `intern`：四次分配、
                // 三次拷贝。现在按精确长度一次分配，中间不产生临时串。
                let joined = {
                    let sa = self.strings.get(*a).map(|s| s.as_str()).unwrap_or("");
                    let sb = self.strings.get(*b).map(|s| s.as_str()).unwrap_or("");
                    let mut out = String::with_capacity(sa.len() + sb.len());
                    out.push_str(sa);
                    out.push_str(sb);
                    out
                };
                Ok(Value::Str(self.alloc_owned(joined)))
            }
            _ => Err(self.err(
                f,
                ip,
                ErrorKind::TypeMismatch,
                format!("`{}` 不支持 {:?} 与 {:?}", op.mnemonic(), lhs.kind(), rhs.kind()),
            )),
        }
    }

    fn compare(
        &self,
        op: Op,
        lhs: &Value,
        rhs: &Value,
        f: &Function,
        ip: usize,
    ) -> Result<bool, RuaError> {
        let ord = match (lhs, rhs) {
            (Value::Int(a), Value::Int(b)) => Some(a.cmp(b)),
            (Value::Int(a), Value::Float(b)) => (*a as f64).partial_cmp(b),
            (Value::Float(a), Value::Int(b)) => a.partial_cmp(&(*b as f64)),
            (Value::Float(a), Value::Float(b)) => a.partial_cmp(b),
            (Value::Str(a), Value::Str(b)) => {
                let sa = self.strings.get(*a);
                let sb = self.strings.get(*b);
                match (sa, sb) {
                    (Some(x), Some(y)) => Some(x.cmp(y)),
                    _ => None,
                }
            }
            (Value::Bool(a), Value::Bool(b)) => Some(a.cmp(b)),
            (Value::None, Value::None) => Some(std::cmp::Ordering::Equal),
            _ => None,
        };

        match op {
            Op::Eq | Op::Ne => {
                let eq = match (lhs, rhs) {
                    (Value::Int(a), Value::Int(b)) => a == b,
                    (Value::Int(a), Value::Float(b)) => (*a as f64) == *b,
                    (Value::Float(a), Value::Int(b)) => *a == (*b as f64),
                    (Value::Float(a), Value::Float(b)) => a == b,
                    (Value::Bool(a), Value::Bool(b)) => a == b,
                    (Value::None, Value::None) => true,
                    (Value::Str(a), Value::Str(b)) => {
                        self.strings.get(*a) == self.strings.get(*b)
                    }
                    // 引用比较：对象 / 数组 / 字典不比结构（§8.5）
                    (x, y) => x.gc_ref().is_some() && x.gc_ref() == y.gc_ref(),
                };
                Ok(if op == Op::Eq { eq } else { !eq })
            }
            _ => {
                let Some(ord) = ord else {
                    return Err(self.err(
                        f,
                        ip,
                        ErrorKind::TypeMismatch,
                        format!("无法比较 {:?} 与 {:?}", lhs.kind(), rhs.kind()),
                    ));
                };
                Ok(match op {
                    Op::Lt => ord.is_lt(),
                    Op::Le => ord.is_le(),
                    Op::Gt => ord.is_gt(),
                    Op::Ge => ord.is_ge(),
                    _ => unreachable!(),
                })
            }
        }
    }

    fn call_builtin(
        &mut self,
        unit: &Unit,
        b: Builtin,
        base: usize,
        argc: usize,
        f: &Function,
        ip: usize,
    ) -> Result<Value, RuaError> {
        if argc != b.arity() as usize {
            return Err(self.err(
                f,
                ip,
                ErrorKind::Arity,
                format!("内建 `{}` 需要 {} 个参数", b.name(), b.arity()),
            ));
        }
        match b {
            Builtin::Print => {
                let v = self.stack[base].clone();
                let text = self.display(&v);
                println!("{text}");
                Ok(Value::None)
            }

            // `to_string(v)`：和 `print` 共用一套渲染，省得两边不一致。
            Builtin::ToStr => {
                let v = self.stack[base].clone();
                let text = self.display(&v);
                let r = self.intern(&text);
                Ok(Value::Str(r))
            }

            // `reflect.type_of(v)`：v1 只认对象。内建类型（int / string / array）
            // 没有 descriptor，返回类型值也就没有意义 —— 直接报错，别给半个答案。
            Builtin::ReflectTypeOf => {
                let Value::Object(r) = self.stack[base].clone() else {
                    return Err(self.err(
                        f,
                        ip,
                        ErrorKind::TypeMismatch,
                        format!(
                            "`reflect.type_of` 只支持对象，实际是 {:?}",
                            self.stack[base].kind()
                        ),
                    ));
                };
                let Some(obj) = self.objects.get(r) else {
                    return Err(self.err(f, ip, ErrorKind::HostError, "对象引用已失效"));
                };
                Ok(Value::Type(obj.desc.type_id))
            }

            // `reflect.implements(v, "Trait")`：查 descriptor 的 traits 表。
            //
            // 非对象一律 false —— 这是**查询**，不是断言。断言由 `x has Shape`
            // 在 emit 层补一句 `Panic`，两者共用这一份判断，不会各说各话。
            Builtin::Implements => {
                let Value::Str(sr) = self.stack[base + 1].clone() else {
                    return Err(self.err(
                        f,
                        ip,
                        ErrorKind::TypeMismatch,
                        format!(
                            "`reflect.implements` 的第二个参数要是 trait 名，实际是 {:?}",
                            self.stack[base + 1].kind()
                        ),
                    ));
                };
                let Some(name) = self.strings.get(sr) else {
                    return Err(self.err(f, ip, ErrorKind::HostError, "字符串引用已失效"));
                };
                let want: &str = name.as_str();
                let hit = match self.stack[base].clone() {
                    Value::Object(r) => match self.objects.get(r) {
                        Some(obj) => obj
                            .desc
                            .traits
                            .iter()
                            .any(|t| unit.symbol(t.trait_sym) == want),
                        None => false,
                    },
                    _ => false,
                };
                Ok(Value::Bool(hit))
            }

            // `reflect.name(t)`：type → 类型名。
            Builtin::ReflectName => {
                let desc = self.type_arg(unit, base, f, ip, "reflect.name")?;
                let full = unit.symbol(desc.name);
                // `reflect.name` 给短名：全名是编译器内部的身份标识
                let short = full.rsplit("::").next().unwrap_or(full);
                let r = self.intern(short);
                Ok(Value::Str(r))
            }

            // `reflect.fields(t)`：只给字段名。要类型的话单独查，别为一个 5 字段的
            // struct 造 5 个 `{ name, type }` 对象 —— 那 5 个对象还要 GC 收。
            Builtin::ReflectFields => {
                let desc = self.type_arg(unit, base, f, ip, "reflect.fields")?;
                let mut items = Vec::with_capacity(desc.fields.len());
                for fd in desc.fields {
                    let s = unit.symbol(fd.name);
                    items.push(Value::Str(self.intern(s)));
                }
                let r = self.alloc_array(items);
                Ok(Value::Array(r))
            }

            // `reflect.get(v, name)`：慢路径。缺字段 → `None`（和 `Dict` 缺键一致，            // §5.4）；v 不是对象 → 报错（那是类型 bug，藏起来查不出）。
            Builtin::ReflectGet => {
                let obj = self.stack[base].clone();
                let key = self.stack[base + 1].clone();
                let Value::Object(r) = obj else {
                    return Err(self.err(
                        f,
                        ip,
                        ErrorKind::TypeMismatch,
                        format!(
                            "`reflect.get` 的第一个参数必须是对象，实际是 {:?}",
                            self.stack[base].kind()
                        ),
                    ));
                };
                let Value::Str(k) = key else {
                    return Err(self.err(
                        f,
                        ip,
                        ErrorKind::TypeMismatch,
                        "`reflect.get` 的字段名必须是 string",
                    ));
                };
                let name = self.strings.get(k).map(|s| s.to_string()).unwrap_or_default();
                let Some(o) = self.objects.get(r) else {
                    return Err(self.err(f, ip, ErrorKind::HostError, "对象引用已失效"));
                };
                for (i, fd) in o.desc.fields.iter().enumerate() {
                    if unit.symbol(fd.name) == name {
                        return Ok(o.fields[i].clone());
                    }
                }
                Ok(Value::None)
            }

            // `Ok(v)` / `Err(e)`：构造 `#{ ok: bool, value: any }`（ADR-007 §4）。
            //
            // 用 Dict 而不是新 `Value` 变体：零表示改动、零 descriptor、零 GC 改动，
            // 且用户可以直接 `print` 出来看到 `#{ "ok": true, "value": 1 }`。
            Builtin::OkVal | Builtin::ErrVal => {
                let payload = self.stack[base].clone();
                let ok = matches!(b, Builtin::OkVal);
                let k_ok = self.intern("ok");
                let k_val = self.intern("value");
                let mut d = Dict::new();
                {
                    let st = Strings(&self.strings);
                    d.insert(&st, Value::Str(k_ok), Value::Bool(ok)).ok();
                    d.insert(&st, Value::Str(k_val), payload).ok();
                }
                let r = self.alloc_dict(d);
                Ok(Value::Dict(r))
            }

            // `Some(v)`：透传。它只是让 `match Some(x)` 读起来和 `Ok(x)` 对称。
            Builtin::SomeVal => Ok(self.stack[base].clone()),
            // 转换函数和指令走同一段逻辑：`to_int(1.9)` 与 `1.9` 上的 `ToInt` 等价
            Builtin::ToIntVal => self.to_int(base, f, ip),
            Builtin::ToFloatVal => self.to_float(base, f, ip),
        }
    }

    /// 取一个 `type` 实参并换成 descriptor。`base` 是第 0 个实参的槽。
    fn type_arg(
        &self,
        unit: &Unit,
        base: usize,
        f: &Function,
        ip: usize,
        who: &str,
    ) -> Result<&'static ClassDescriptor, RuaError> {
        let Value::Type(t) = self.stack[base].clone() else {
            return Err(self.err(
                f,
                ip,
                ErrorKind::TypeMismatch,
                format!("`{who}` 需要 type 参数，实际是 {:?}", self.stack[base].kind()),
            ));
        };
        unit.type_at(t.0).ok_or_else(|| {
            self.err(
                f,
                ip,
                ErrorKind::HostError,
                format!("类型编号 {} 不在本单元的类型表里", t.0),
            )
        })
    }

    /// 数组方法。`base` 是接收者所在的槽（`a+1`），参数从 `base+1` 起。
    ///
    /// 为什么在 VM 里按名字查表而不是走 descriptor：`array` 是内建类型，
    /// 没有 `ClassDescriptor`，也不该为它造一个 —— 它的"方法"其实是语言运行时
    /// 的一部分，和 `print` 同级。
    #[allow(clippy::too_many_arguments)]
    fn array_method(
        &mut self,
        frame_base: usize,
        a: usize,
        argc: usize,
        name: SymbolId,
        unit: &Unit,
        f: &Function,
        ip: usize,
    ) -> Result<Value, RuaError> {
        let base = frame_base + a + 1;
        let Value::Array(r) = self.stack[base].clone() else {
            return Err(self.err(f, ip, ErrorKind::TypeMismatch, "数组方法需要 array"));
        };
        let who = unit.symbol(name);

        // 先做参数个数检查，再动手 —— 半途改了一半才发现参数错是最难查的。
        let want = match who {
            "len" | "pop" => 0,
            "push" | "contains" | "remove" => 1,
            "insert" => 2,
            other => {
                return Err(self.err(
                    f,
                    ip,
                    ErrorKind::FieldNotFound,
                    format!("array 没有方法 `{other}`（有：len / push / pop / contains / insert / remove）"),
                ))
            }
        };
        if argc != want {
            return Err(self.err(
                f,
                ip,
                ErrorKind::Arity,
                format!("`array.{who}` 需要 {want} 个参数，实际 {}", argc),
            ));
        }

        match who {
            "len" => Ok(Value::Int(
                self.arrays.get(r).map(|v| v.len()).unwrap_or(0) as i64
            )),
            "push" => {
                let v = self.stack[base + 1].clone();
                match self.arrays.get_mut(r) {
                    Some(vec) => {
                        vec.push(v);
                        Ok(Value::None)
                    }
                    None => Err(self.err(f, ip, ErrorKind::HostError, "array 引用已失效")),
                }
            }
            "pop" => match self.arrays.get_mut(r) {
                Some(vec) => Ok(vec.pop().unwrap_or(Value::None)),
                None => Err(self.err(f, ip, ErrorKind::HostError, "array 引用已失效")),
            },
            "contains" => {
                let want = self.stack[base + 1].clone();
                match self.arrays.get(r) {
                    Some(vec) => Ok(Value::Bool(vec.iter().any(|v| self.values_eq(v, &want)))),
                    None => Err(self.err(f, ip, ErrorKind::HostError, "array 引用已失效")),
                }
            }
            "insert" => {
                let at = self.stack[base + 1].clone();
                let v = self.stack[base + 2].clone();
                let Value::Int(i) = at else {
                    return Err(self.err(f, ip, ErrorKind::TypeMismatch, "`insert` 的位置必须是 int"));
                };
                // 先量长度、判越界，再拿可变借用：借用一旦活到 `self.err` 就冲突。
                let len = self.arrays.get(r).map(|v| v.len()).unwrap_or(0);
                if i < 0 || i as usize > len {
                    return Err(self.err(
                        f,
                        ip,
                        ErrorKind::IndexOutOfBounds,
                        format!("插入位置 {i} 越界（长度 {len}）"),
                    ));
                }
                match self.arrays.get_mut(r) {
                    Some(vec) => {
                        // 允许插在末尾（`i == len`），这与 `push` 等价
                        vec.insert(i as usize, v);
                        Ok(Value::None)
                    }
                    None => Err(self.err(f, ip, ErrorKind::HostError, "array 引用已失效")),
                }
            }
            "remove" => {
                let at = self.stack[base + 1].clone();
                let Value::Int(i) = at else {
                    return Err(self.err(f, ip, ErrorKind::TypeMismatch, "`remove` 的位置必须是 int"));
                };
                let len = self.arrays.get(r).map(|v| v.len()).unwrap_or(0);
                if i < 0 || i as usize >= len {
                    return Err(self.err(
                        f,
                        ip,
                        ErrorKind::IndexOutOfBounds,
                        format!("删除位置 {i} 越界（长度 {len}）"),
                    ));
                }
                match self.arrays.get_mut(r) {
                    Some(vec) => Ok(vec.remove(i as usize)),
                    None => Err(self.err(f, ip, ErrorKind::HostError, "array 引用已失效")),
                }
            }
            _ => unreachable!("want 已经穷举过方法名"),
        }
    }

    /// 字典方法。和 [`Self::array_method`] 一样：内建类型没有 descriptor，
    /// 方法名在 VM 里查。
    #[allow(clippy::too_many_arguments)]
    fn dict_method(
        &mut self,
        frame_base: usize,
        a: usize,
        argc: usize,
        name: SymbolId,
        unit: &Unit,
        f: &Function,
        ip: usize,
    ) -> Result<Value, RuaError> {
        let base = frame_base + a + 1;
        let Value::Dict(r) = self.stack[base].clone() else {
            return Err(self.err(f, ip, ErrorKind::TypeMismatch, "字典方法需要 dict"));
        };
        let who = unit.symbol(name);

        let want = match who {
            "len" | "keys" | "values" => 0,
            "has" => 1,
            other => {
                return Err(self.err(
                    f,
                    ip,
                    ErrorKind::FieldNotFound,
                    format!("dict 没有方法 `{other}`（有：len / has / keys / values）"),
                ))
            }
        };
        if argc != want {
            return Err(self.err(
                f,
                ip,
                ErrorKind::Arity,
                format!("`dict.{who}` 需要 {want} 个参数，实际 {argc}"),
            ));
        }

        match who {
            "len" => Ok(Value::Int(
                self.dicts.get(r).map(|d| d.len()).unwrap_or(0) as i64
            )),
            // `has` 才区分"没有"和"存了 None"（§5.4）
            "has" => {
                let k = self.stack[base + 1].clone();
                let st = Strings(&self.strings);
                match self.dicts.get(r) {
                    Some(d) => Ok(Value::Bool(d.contains(&st, &k))),
                    None => Err(self.err(f, ip, ErrorKind::HostError, "dict 引用已失效")),
                }
            }
            // `keys` / `values` 按插入顺序导出成 array
            "keys" | "values" => {
                let mut items = Vec::new();
                match self.dicts.get(r) {
                    Some(d) => {
                        if who == "keys" {
                            for k in d.keys() {
                                items.push(k.clone());
                            }
                        } else {
                            for v in d.values() {
                                items.push(v.clone());
                            }
                        }
                    }
                    None => return Err(self.err(f, ip, ErrorKind::HostError, "dict 引用已失效")),
                }
                let arr = self.alloc_array(items);
                Ok(Value::Array(arr))
            }
            _ => unreachable!("want 已经穷举过方法名"),
        }
    }

    /// 值相等。语言层面没有 `==` 对对象/数组的深比较，这里也只做浅比较：
    /// 容器比引用，字符串比内容。
    fn values_eq(&self, a: &Value, b: &Value) -> bool {
        match (a, b) {
            (Value::None, Value::None) => true,
            (Value::Bool(x), Value::Bool(y)) => x == y,
            (Value::Int(x), Value::Int(y)) => x == y,
            (Value::Float(x), Value::Float(y)) => x == y,
            (Value::Str(x), Value::Str(y)) => {
                self.strings.get(*x) == self.strings.get(*y)
            }
            (Value::Array(x), Value::Array(y)) => x == y,
            (Value::Dict(x), Value::Dict(y)) => x == y,
            (Value::Object(x), Value::Object(y)) => x == y,
            (Value::Type(x), Value::Type(y)) => x == y,
            _ => false,
        }
    }

    /// `Display` 的兜底实现：未实现 `Display` 的对象打印 `<类型名#槽号>`（§3.6）。
    ///
    /// 顶层不加引号（`print("a")` → `a`），容器里的人加引号
    /// （`print(["a"])` → `["a"]`）—— 否则 `{name: Rua}` 分不清哪个是字符串。
    fn display(&self, v: &Value) -> String {
        self.render(v, false)
    }

    fn render(&self, v: &Value, quoted: bool) -> String {
        match v {
            Value::None => "None".into(),
            Value::Bool(b) => b.to_string(),
            Value::Int(i) => i.to_string(),
            Value::Float(f) => fmt_float(*f),
            Value::Str(r) => {
                let s = self.strings.get(*r).map(|s| s.to_string()).unwrap_or_default();
                if quoted {
                    format!("\"{s}\"")
                } else {
                    s
                }
            }
            Value::Array(r) => match self.arrays.get(*r) {
                Some(items) => {
                    let inner: Vec<String> = items.iter().map(|i| self.render(i, true)).collect();
                    format!("[{}]", inner.join(", "))
                }
                None => "<array?>".into(),
            },
            Value::Func(FuncRef(i)) => format!("<fn#{i}>"),
            Value::Type(t) => format!("<type#{}>", t.0),
            Value::Object(r) => match self.objects.get(*r) {
                Some(o) => {
                    // 显示短名：`geo::a::Point` → `Point`（限定名只用于身份比较）
                    let short = o.name.rsplit("::").next().unwrap_or(o.name);
                    format!("<{short}#{}>", r.index())
                },
                None => "<object?>".into(),
            },
            // 打印按插入顺序：`{"a": 1, "b": 2}`。删过的空洞自然被跳过。
            Value::Dict(r) => match self.dicts.get(*r) {
                Some(d) => {
                    let inner: Vec<String> = d
                        .iter()
                        .map(|(k, v)| format!("{}: {}", self.render(k, true), self.render(v, true)))
                        .collect();
                    format!("{{{}}}", inner.join(", "))
                }
                None => "<dict?>".into(),
            },
            Value::Future(r) => {
                format!("<{:?}#{}>", v.kind(), r.index())
            }
        }
    }
}

/// 把 `strings` 借给 `Dict` 做键比较。
///
/// 单独抽出来是为了让 `dicts.get_mut(..)` 与它同时存在 —— 两个不同字段，
/// 借用检查器能分开算；直接传 `&self` 就不行了。
struct Strings<'a>(&'a Arena<String>);

impl rua_core::dict::StrStore for Strings<'_> {
    fn str_at(&self, r: GcRef) -> &str {
        self.0.get(r).map(|s| s.as_ref()).unwrap_or("")
    }
}

/// 浮点显示：整数形态不加 `.0`（`print(2.0)` → `2`），与 Rune 一致。
fn fmt_float(f: f64) -> String {
    if f.is_finite() && f.fract() == 0.0 && f.abs() < 1e16 {
        format!("{}", f as i64)
    } else {
        format!("{f}")
    }
}

impl Default for Vm {
    fn default() -> Self {
        Self::new()
    }
}

/// `Kind` 只在这里被用到一次，保住"值的分类是约定"这条。
#[allow(dead_code)]
fn _kind_is_used(k: Kind) -> u8 {
    k as u8
}
