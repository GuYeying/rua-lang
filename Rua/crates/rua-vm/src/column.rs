//! `column<P>`：列式容器（ADR-090）。
//!
//! # 它是什么
//!
//! 一个 `column<P>` 装的是"很多个 `P`"，但**按字段存**：`P` 有 3 个字段就有 3 列，
//! 每列是一条连续的 `Vec<Value>`。行号是列内下标。
//!
//! 和 `array<P>` 的差别只有存储顺序，可这个差别决定了成本：
//! `ps.map(|p| p.hp)` 在行式数组上要按 96 字节的步长跳 20 万次（每个对象一次
//! cache miss），在列上就是顺着一条 `hp` 列走 —— 20 万个 16 字节值，1.6 MB 顺序读。
//!
//! # 语义：读一行是**拷贝**
//!
//! `c[i]` 返回的是一个新造的对象，改它不回写。这不是偷懒，是列式存储的必然：
//! 列里没有"对象"这个东西，给不出一个指向某一行的引用。真要与"改一行"，
//! 写法是 `c[i] = 改好的那份`。整批改一个字段用
//! `c.update(|p| { p.hp = p.hp - d })`（ADR-094）—— 那条路径明确写回列；
//! 判定在 `rua_bytecode::fuse::analyze_update`，执行在本文件的 `column_update`。
//!
//! 这条和 `array<P>` 的差别必须在文档里说清楚（`book/zh/src/arrays.md`），
//! 否则 `let p = arr[0]; p.hp = 1` 与 `let p = c[0]; p.hp = 1` 看着一样、
//! 结果不同的两种写法会咬人。
//!
//! # 为什么值得
//!
//! 见 ADR-090 §4：整批读一个字段从 42 ns/元素降到个位数。代价是"读一行"比
//! 行式数组贵（要跨 N 列各取一个），所以它适合**整列批处理**，不适合
//! "随机取一行改一个字段"。

use rua_bytecode::fuse::{Arg, CondValue, UpdateCond, UpdateStep, UpdateValue};
use rua_core::descriptor::ClassDescriptor;
use rua_core::{ErrorKind, GcRef, RuaError, Span, Value};

use crate::Vm;

/// 一组列。
pub(crate) struct Column {
    /// 每行都是这个类型的对象。
    ///
    /// `&'static`：descriptor 进程级（和 `Object.desc` 同一个约定），
    /// 所以列组可以在任何一个 `Vm` 里被描述，不依赖 `Unit` 还活着。
    pub(crate) desc: &'static ClassDescriptor,
    /// 类型名（含模块前缀）。显示与报错用，不参与身份判断。
    pub(crate) name: &'static str,
    /// 每个字段一列，各列等长。
    pub(crate) cols: Vec<Vec<Value>>,
}

impl Column {
    pub(crate) fn rows(&self) -> usize {
        self.cols.first().map(|c| c.len()).unwrap_or(0)
    }

    /// 从一行对象里取值填进第 `row` 行。长度不够就先补 `None`。
    fn put_row(&mut self, row: usize, fields: &[Value]) {
        for (i, col) in self.cols.iter_mut().enumerate() {
            while col.len() <= row {
                col.push(Value::None);
            }
            col[row] = fields.get(i).cloned().unwrap_or(Value::None);
        }
    }

    fn push_row(&mut self, fields: &[Value]) {
        for (i, col) in self.cols.iter_mut().enumerate() {
            col.push(fields.get(i).cloned().unwrap_or(Value::None));
        }
    }
}

impl Vm {
    /// `array<P>.to_column()`：把一个行式数组翻成列。
    ///
    /// 元素必须全是对象、且同一 descriptor —— 混类型的"列"没有列可言，
    /// 与其偷偷退化成 `array`，不如报错让人把类型写清楚。
    pub(crate) fn array_to_column(
        &mut self,
        r: GcRef,
        f: &rua_bytecode::Function,
        ip: usize,
    ) -> Result<Value, RuaError> {
        let _ = (f, ip);
        let items = self.arrays.get(r).cloned().unwrap_or_default();
        let Some(first) = items.first() else {
            return Err(RuaError::new(
                ErrorKind::TypeMismatch,
                "`to_column()` needs at least one row to learn the type".to_string(),
                Span::empty(),
            ));
        };
        let Value::Object(head) = first else {
            return Err(RuaError::new(
                ErrorKind::TypeMismatch,
                "`to_column()` needs an array of objects (a struct value)".to_string(),
                Span::empty(),
            ));
        };
        let Some(head_obj) = self.objects.get(*head) else {
            return Err(stale("object"));
        };
        let desc = head_obj.desc;
        let name = head_obj.name;
        let width = desc.fields.len();

        let mut cols = vec![Vec::with_capacity(items.len()); width];
        for (row, it) in items.iter().enumerate() {
            let Value::Object(r) = it else {
                return Err(RuaError::new(
                    ErrorKind::TypeMismatch,
                    format!("row {row} is not an object, so it cannot join a column"),
                    Span::empty(),
                ));
            };
            let Some(o) = self.objects.get(*r) else {
                return Err(stale("object"));
            };
            // 指针比，不比名字：同名不同模块的两个 struct 是两种类型。
            if !std::ptr::eq(o.desc, desc) {
                return Err(RuaError::new(
                    ErrorKind::TypeMismatch,
                    format!(
                        "row {row} is `{}`, not `{name}` — a column holds one type of row",
                        o.name
                    ),
                    Span::empty(),
                ));
            }
            for (i, col) in cols.iter_mut().enumerate() {
                col.push(o.fields.get(i).cloned().unwrap_or(Value::None));
            }
        }
        Ok(Value::Column(self.alloc_column(Column { desc, name, cols })))
    }

    /// `c[i]`：按行拼一个**新对象**出来。
    pub(crate) fn column_row(
        &mut self,
        r: GcRef,
        i: i64,
        f: &rua_bytecode::Function,
        ip: usize,
    ) -> Result<Value, RuaError> {
        let Some((desc, name, rows)) = self.columns.get(r).map(|c| (c.desc, c.name, c.rows())) else {
            return Err(stale("column"));
        };
        if i < 0 || i as usize >= rows {
            return Err(self.err(
                f,
                ip,
                ErrorKind::IndexOutOfBounds,
                format!("index {i} is out of bounds ({} rows)", rows),
            ));
        }
        let row = i as usize;
        let Some(col) = self.columns.get(r) else {
            return Err(stale("column"));
        };
        let fields: Vec<Value> = col
            .cols
            .iter()
            .map(|c| c[row].clone())
            .collect();
        let r = self.alloc_object(crate::Object {
            desc,
            name,
            fields: fields.into(),
        });
        Ok(Value::Object(r))
    }

    /// `c[i] = p`：把一份对象拆进各列。
    ///
    /// 类型不一致就报错 —— 列的形状在建立时就定了，塞一列不存在的字段进去
    /// 等于悄悄丢数据。
    pub(crate) fn column_set_row(
        &mut self,
        r: GcRef,
        i: i64,
        v: Value,
        f: &rua_bytecode::Function,
        ip: usize,
    ) -> Result<(), RuaError> {
        let Some((desc, rows)) = self.columns.get(r).map(|c| (c.desc, c.rows())) else {
            return Err(stale("column"));
        };
        if i < 0 || i as usize >= rows {
            return Err(self.err(
                f,
                ip,
                ErrorKind::IndexOutOfBounds,
                format!("index {i} is out of bounds ({rows} rows)"),
            ));
        }
        let Value::Object(obj) = v else {
            return Err(self.err(
                f,
                ip,
                ErrorKind::TypeMismatch,
                "a column row must be assigned an object of its row type",
            ));
        };
        let Some(o) = self.objects.get(obj) else {
            return Err(stale("object"));
        };
        if !std::ptr::eq(o.desc, desc) {
            return Err(self.err(
                f,
                ip,
                ErrorKind::TypeMismatch,
                format!(
                    "this column holds `{}`, not `{}`",
                    self.columns
                        .get(r)
                        .map(|c| c.name)
                        .unwrap_or("<column?>"),
                    o.name
                ),
            ));
        }
        let fields = o.fields.to_vec();
        if let Some(col) = self.columns.get_mut(r) {
            col.put_row(i as usize, &fields);
        }
        Ok(())
    }

    /// `c.push(p)`。
    pub(crate) fn column_push(
        &mut self,
        r: GcRef,
        v: Value,
        f: &rua_bytecode::Function,
        ip: usize,
    ) -> Result<(), RuaError> {
        let Some(desc) = self.columns.get(r).map(|c| c.desc) else {
            return Err(stale("column"));
        };
        let Value::Object(obj) = v else {
            return Err(self.err(
                f,
                ip,
                ErrorKind::TypeMismatch,
                "a column can only push an object of its row type",
            ));
        };
        let Some(o) = self.objects.get(obj) else {
            return Err(stale("object"));
        };
        if !std::ptr::eq(o.desc, desc) {
            return Err(self.err(
                f,
                ip,
                ErrorKind::TypeMismatch,
                format!(
                    "this column holds `{}`, not `{}`",
                    self.columns
                        .get(r)
                        .map(|c| c.name)
                        .unwrap_or("<column?>"),
                    o.name
                ),
            ));
        }
        let fields = o.fields.to_vec();
        if let Some(col) = self.columns.get_mut(r) {
            col.push_row(&fields);
        }
        Ok(())
    }

    /// `c.to_array()`：逐行拼回行式数组。
    pub(crate) fn column_to_array(&mut self, r: GcRef) -> Value {
        let Some(rows) = self.columns.get(r).map(|c| c.rows()) else {
            return Value::Array(self.alloc_array(Vec::new()));
        };
        let mut out = Vec::with_capacity(rows);
        for i in 0..rows {
            // 直接在这里拼，绕过 `column_row` 的边界检查（这一趟刚查过行数）。
            let Some((desc, name)) = self.columns.get(r).map(|c| (c.desc, c.name)) else {
                break;
            };
            let fields: Vec<Value> = self
                .columns
                .get(r)
                .map(|c| c.cols.iter().map(|col| col[i].clone()).collect())
                .unwrap_or_default();
            let obj = self.alloc_object(crate::Object {
                desc,
                name,
                fields: fields.into(),
            });
            out.push(Value::Object(obj));
        }
        Value::Array(self.alloc_array(out))
    }

    /// `c.map(...)` 的列式快路径。
    ///
    /// 计划必须是"只读同一个字段"（`|p| p.hp`）—— 那正好是一整列，
    /// 直接 `clone` 出来就是结果数组，一个对象都不用造。
    /// 其它形状（方法调用、多步、算术）一律回退到 `to_array()` + 普通内核：
    /// 语义完全一样，只是要先把行拼出来。
    pub(crate) fn column_map_field(
        &mut self,
        r: GcRef,
        idx: usize,
    ) -> Option<Vec<Value>> {
        let col = self.columns.get(r)?;
        let field = col.cols.get(idx)?;
        Some(field.to_vec())
    }

    /// 列式就地字段更新（`c.update(|p| { ... })`）。
    ///
    /// 闭包形状能进 `fuse::analyze_update` 时走**列内核**：直接改 `Vec<Value>`，
    /// 不造对象、不进解释器。支持无条件单字段更新（整列一条紧循环）和
    /// if / else / else-if / match 字面量臂的**批量条件分支**（逐行判条件、
    /// 只对命中的行动手）；算术交回 `Vm::arith`、比较交回 `Vm::compare`
    /// （整数各有一条快路），溢出 / 除零 / 类型不匹配的语义与逐行解释同一份代码。
    ///
    /// 认不出的形状回退逐行解释 + 写回列，语义等价。快路径失败的**唯一**动静是
    /// `fused_runs` 不加一。
    fn column_update(
        &mut self,
        r: GcRef,
        base: usize,
        unit: &rua_bytecode::Unit,
        f: &rua_bytecode::Function,
        ip: usize,
    ) -> Result<Value, RuaError> {
        let fv = self.stack[base + 1].clone();
        let Some((idx, ups)) = self.callable_of(&fv) else {
            return Err(self.err(
                f,
                ip,
                ErrorKind::TypeMismatch,
                format!(
                    "`column.update(f)` needs a function, found {}",
                    Self::value_type_name(&fv)
                ),
            ));
        };
        if let Some(plan) = self.update_plan(unit, idx) {
            if plan.captures_needed() <= ups.len() && self.column_has_fields(r, &plan) {
                let Some(func) = unit.functions.get(idx) else {
                    return Err(stale("function"));
                };
                let args = self.resolve_update_args(&plan, func, &ups)?;
                self.run_update_plan(r, &plan, &args, f, ip)?;
                self.fused_runs += 1;
                return Ok(Value::None);
            }
        }
        // 回退：逐行解释 + 写回。`update` 的语义就是"改列"，兜底也必须改列，
        // 不能像 `for_each` 那样落在行拷贝上。
        let rows = self.columns.get(r).map(|c| c.rows()).unwrap_or(0);
        for row in 0..rows {
            let obj = self.column_row(r, row as i64, f, ip)?;
            self.run_nested(unit, idx, &ups, std::slice::from_ref(&obj))?;
            self.column_set_row(r, row as i64, obj, f, ip)?;
        }
        Ok(Value::None)
    }

    /// 计划里要读/写的字段名是不是都在这一列的 descriptor 里。
    /// 缺字段就回退 —— 让解释器照常报出 `field not found`，而不是在内核里猜。
    fn column_has_fields(&self, r: GcRef, plan: &rua_bytecode::fuse::UpdatePlan) -> bool {
        let Some(desc) = self.columns.get(r).map(|c| c.desc) else {
            return false;
        };
        plan.fields().iter().all(|sym| {
            let sym = rua_core::span::SymbolId(*sym);
            desc.fields.iter().any(|x| x.name == sym)
        })
    }

    /// 把计划里的 `Arg`（常量 / 捕获）一次性解析成 `Value`：每趟 `update` 一次，
    /// 不是每行一次。常量里的字符串也只 intern 一次。
    fn resolve_update_args(
        &mut self,
        plan: &rua_bytecode::fuse::UpdatePlan,
        func: &rua_bytecode::Function,
        ups: &[Value],
    ) -> Result<Vec<(Arg, Value)>, RuaError> {
        let mut out: Vec<(Arg, Value)> = Vec::new();
        for a in plan.args() {
            if out.iter().any(|(k, _)| *k == a) {
                continue;
            }
            let v = match a {
                Arg::Const(k) => self.const_value(func, k)?,
                Arg::Capture(k) => ups.get(k as usize).cloned().unwrap_or(Value::None),
                Arg::Bool(b) => Value::Bool(b),
            };
            out.push((a, v));
        }
        Ok(out)
    }

    /// 按计划驱动列。单步无条件更新保持"整列一条紧循环"的快路径；
    /// 其余（条件分支 / 多步）逐行按步骤执行。
    fn run_update_plan(
        &mut self,
        r: GcRef,
        plan: &rua_bytecode::fuse::UpdatePlan,
        args: &[(Arg, Value)],
        f: &rua_bytecode::Function,
        ip: usize,
    ) -> Result<(), RuaError> {
        if plan.steps.len() == 1 {
            if let UpdateStep::Action(a) = &plan.steps[0] {
                let Some(ci) = self.column_field_index(r, a.sym) else {
                    return Err(stale("column"));
                };
                let arg = arg_of(args, a.value.arg());
                return self.column_update_field(r, ci, a.value, &arg, f, ip);
            }
        }
        // 分支 / 多步：整组列先搬出来，行循环里才能自由 `&mut self` 调
        // `arith` / `compare`。出错也要放回 —— 列不能被留空。
        let Some(col) = self.columns.get_mut(r) else {
            return Err(stale("column"));
        };
        let desc = col.desc;
        let rows = col.rows();
        let mut cols = std::mem::take(&mut col.cols);
        let out = self.exec_update_steps(&mut cols, desc, rows, &plan.steps, args, f, ip);
        if let Some(c) = self.columns.get_mut(r) {
            c.cols = cols;
        }
        out
    }

    fn exec_update_steps(
        &mut self,
        cols: &mut [Vec<Value>],
        desc: &ClassDescriptor,
        rows: usize,
        steps: &[UpdateStep],
        args: &[(Arg, Value)],
        f: &rua_bytecode::Function,
        ip: usize,
    ) -> Result<(), RuaError> {
        for step in steps {
            match step {
                UpdateStep::Action(a) => {
                    let ci = field_ci(desc, a.sym)?;
                    self.apply_action_col(cols, ci, a.value, args, f, ip)?;
                }
                UpdateStep::Branch(b) => {
                    // 进每行循环之前先把这一支解析好：字段名换成列号、Arg 换成
                    // 这一趟已经取好的 Value。行循环里不再查表、不再按 Arg 找值。
                    let otherwise = compile_actions(&b.otherwise, desc, args)?;
                    // 每条臂同时留两套形态：扁平程序（整数/bool 快路径）和原
                    // 递归树（非整数 / 溢出 / 除零时按行回退，语义与报错一字不差）。
                    let mut arms: Vec<(PrepCond, CondProgram, Vec<FastAction>)> =
                        Vec::with_capacity(b.arms.len());
                    for arm in &b.arms {
                        let cond = prep_cond(&arm.cond, desc, args)?;
                        let prog = compile_cond_prog(&cond);
                        arms.push((cond, prog, compile_actions(&arm.actions, desc, args)?));
                    }
                    for row in 0..rows {
                        // 顺序试探臂：第一条成立的执行它的动作；都不成立走 otherwise。
                        let mut chosen: &[FastAction] = &otherwise;
                        for (cond, prog, acts) in &arms {
                            let ok = match eval_cond_prog(cols, row, prog) {
                                CondFast::True => true,
                                CondFast::False => false,
                                CondFast::Slow => self.eval_cond(cols, row, cond, f, ip)?,
                            };
                            if ok {
                                chosen = acts;
                                break;
                            }
                        }
                        for act in chosen {
                            match act {
                                FastAction::Assign { ci, value } => {
                                    cols[*ci][row] = value.clone();
                                }
                                FastAction::ArithInt { ci, op, rhs } => {
                                    let done = {
                                        let cell = &mut cols[*ci][row];
                                        if let Value::Int(x) = cell {
                                            if let Some(v) = op.checked(*x, *rhs) {
                                                *cell = Value::Int(v);
                                                true
                                            } else {
                                                false
                                            }
                                        } else {
                                            false
                                        }
                                    };
                                    if !done {
                                        // 溢出 / 除零 / 非整数：交回完整语义。
                                        let cur = cols[*ci][row].clone();
                                        let nv = self.column_update_arith(
                                            op.to_op(),
                                            &cur,
                                            &Value::Int(*rhs),
                                            f,
                                            ip,
                                        )?;
                                        cols[*ci][row] = nv;
                                    }
                                }
                                FastAction::Slow(prep) => {
                                    self.apply_action_row(cols, row, prep, f, ip)?;
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// 整列执行一条动作（多步无条件更新里的每一步）。
    fn apply_action_col(
        &mut self,
        cols: &mut [Vec<Value>],
        ci: usize,
        value: UpdateValue,
        args: &[(Arg, Value)],
        f: &rua_bytecode::Function,
        ip: usize,
    ) -> Result<(), RuaError> {
        match value {
            UpdateValue::Assign(arg) => {
                let v = arg_of(args, arg);
                for slot in cols[ci].iter_mut() {
                    *slot = v.clone();
                }
                Ok(())
            }
            UpdateValue::Arith { op, arg } => {
                let a = arg_of(args, arg);
                for v in cols[ci].iter_mut() {
                    let cur = v.clone();
                    *v = self.column_update_arith(op, &cur, &a, f, ip)?;
                }
                Ok(())
            }
        }
    }

    /// 对这一行的某一列执行一条预解析好的动作（条件分支里用）。
    fn apply_action_row(
        &mut self,
        cols: &mut [Vec<Value>],
        row: usize,
        act: &PrepAction,
        f: &rua_bytecode::Function,
        ip: usize,
    ) -> Result<(), RuaError> {
        let nv = match act.value {
            UpdateValue::Assign(_) => act.arg.clone(),
            UpdateValue::Arith { op, .. } => {
                // 整数快路：不克隆当前格、不查 `Value` 枚举两遍。
                if let (Value::Int(x), Value::Int(y)) = (&cols[act.ci][row], &act.arg) {
                    if let Some(v) = int_arith(op, *x, *y) {
                        cols[act.ci][row] = Value::Int(v);
                        return Ok(());
                    }
                }
                let cur = cols[act.ci][row].clone();
                self.column_update_arith(op, &cur, &act.arg, f, ip)?
            }
        };
        cols[act.ci][row] = nv;
        Ok(())
    }

    /// 判一行的分支条件。语义交回 `Vm::compare`（整数一条快路）；
    /// 非 bool 的 `if p.alive` 报错文案与解释器 `JumpIfNot` 一致；
    /// `&&` / `||` 保持短路（左边定胜负时不求值右边，右边的除零等错误不触发）。
    fn eval_cond(
        &mut self,
        cols: &[Vec<Value>],
        row: usize,
        cond: &PrepCond,
        f: &rua_bytecode::Function,
        ip: usize,
    ) -> Result<bool, RuaError> {
        match cond {
            PrepCond::Cmp { lhs, op, rhs } => {
                // 两侧都是"直接取值"（字段/常量/捕获）时不克隆，直接借出来比；
                // 带算术的一侧先算出 Value 再比。
                match (lhs, rhs) {
                    (PrepValue::Col(a), PrepValue::Col(b)) => {
                        self.cmp_values(*op, &cols[*a][row], &cols[*b][row], f, ip)
                    }
                    (PrepValue::Col(a), PrepValue::Val(y)) => {
                        self.cmp_values(*op, &cols[*a][row], y, f, ip)
                    }
                    (PrepValue::Val(x), PrepValue::Col(b)) => {
                        self.cmp_values(*op, x, &cols[*b][row], f, ip)
                    }
                    (PrepValue::Val(x), PrepValue::Val(y)) => self.cmp_values(*op, x, y, f, ip),
                    _ => {
                        let lv = self.eval_prep_value(cols, row, lhs, f, ip)?;
                        let rv = self.eval_prep_value(cols, row, rhs, f, ip)?;
                        self.cmp_values(*op, &lv, &rv, f, ip)
                    }
                }
            }
            PrepCond::BoolCol(ci) => match &cols[*ci][row] {
                Value::Bool(b) => Ok(*b),
                _ => Err(self.err(
                    f,
                    ip,
                    ErrorKind::TypeMismatch,
                    "a branch condition must be bool (Rua has no truthiness)",
                )),
            },
            PrepCond::Not(inner) => Ok(!self.eval_cond(cols, row, inner, f, ip)?),
            PrepCond::And(l, r) => {
                if !self.eval_cond(cols, row, l, f, ip)? {
                    return Ok(false);
                }
                self.eval_cond(cols, row, r, f, ip)
            }
            PrepCond::Or(l, r) => {
                if self.eval_cond(cols, row, l, f, ip)? {
                    return Ok(true);
                }
                self.eval_cond(cols, row, r, f, ip)
            }
        }
    }

    /// 两值比较：整数走六种快路，其它类型（浮点/字符串/bool 等）交回
    /// `Vm::compare`，与解释器的比较语义同一份代码。
    fn cmp_values(
        &self,
        op: rua_bytecode::Op,
        lv: &Value,
        rv: &Value,
        f: &rua_bytecode::Function,
        ip: usize,
    ) -> Result<bool, RuaError> {
        if let (Value::Int(x), Value::Int(y)) = (lv, rv) {
            return Ok(match op {
                rua_bytecode::Op::Eq => x == y,
                rua_bytecode::Op::Ne => x != y,
                rua_bytecode::Op::Lt => x < y,
                rua_bytecode::Op::Le => x <= y,
                rua_bytecode::Op::Gt => x > y,
                rua_bytecode::Op::Ge => x >= y,
                _ => unreachable!("only the six comparison ops reach here"),
            });
        }
        self.compare(op, lv, rv, f, ip)
    }

    /// 求条件里一侧表达式的值（字段读列、标量取预解析值、算术逐节点算）。
    /// 算术复用 `column_update_arith`：整数 checked 快路，溢出/除零/浮点/
    /// 字符串交回 `Vm::arith`，与解释器同一份语义。
    fn eval_prep_value(
        &mut self,
        cols: &[Vec<Value>],
        row: usize,
        v: &PrepValue,
        f: &rua_bytecode::Function,
        ip: usize,
    ) -> Result<Value, RuaError> {
        Ok(match v {
            PrepValue::Col(ci) => cols[*ci][row].clone(),
            PrepValue::Val(x) => x.clone(),
            PrepValue::Arith { op, lhs, rhs } => {
                // 常见快路：两侧都是直接取值的整数 —— 不克隆、直接 checked 算；
                // 溢出 / 除零 / 非整数落到下面走完整语义（报错文案与解释器一致）。
                if let (Some(l), Some(r)) = (
                    prep_int_value(cols, row, lhs),
                    prep_int_value(cols, row, rhs),
                ) {
                    if let Some(n) = int_arith(*op, l, r) {
                        return Ok(Value::Int(n));
                    }
                }
                let l = self.eval_prep_value(cols, row, lhs, f, ip)?;
                let r = self.eval_prep_value(cols, row, rhs, f, ip)?;
                self.column_update_arith(*op, &l, &r, f, ip)?
            }
        })
    }

    /// 字段名 → 这一列里的列号（`desc.fields` 的下标）。
    fn column_field_index(&self, r: GcRef, sym: u32) -> Option<usize> {
        let desc = self.columns.get(r)?.desc;
        desc.fields
            .iter()
            .position(|x| x.name == rua_core::span::SymbolId(sym))
    }

    /// 列内核快路径：把第 `ci` 列按一条无条件动作整条改掉。
    fn column_update_field(
        &mut self,
        r: GcRef,
        ci: usize,
        value: UpdateValue,
        arg: &Value,
        f: &rua_bytecode::Function,
        ip: usize,
    ) -> Result<(), RuaError> {
        let Some(col) = self
            .columns
            .get_mut(r)
            .and_then(|c| c.cols.get_mut(ci))
        else {
            return Err(stale("column"));
        };
        // 整条列先搬出来：`arith` 要 `&mut self`，不能一边借 `columns` 一边调它。
        // 出错也要放回原位 —— 列不能被留空。
        let mut vals = std::mem::take(col);
        let out = match value {
            UpdateValue::Assign(_) => {
                for v in vals.iter_mut() {
                    *v = arg.clone();
                }
                Ok(())
            }
            UpdateValue::Arith { op, .. } => {
                let mut out = Ok(());
                for v in vals.iter_mut() {
                    match self.column_update_arith(op, v, arg, f, ip) {
                        Ok(nv) => *v = nv,
                        Err(e) => {
                            out = Err(e);
                            break;
                        }
                    }
                }
                out
            }
        };
        if let Some(col) = self
            .columns
            .get_mut(r)
            .and_then(|c| c.cols.get_mut(ci))
        {
            *col = vals;
        }
        out
    }

    /// 一格算术更新：整数走无分配的 checked 快路；溢出 / 除零 / 浮点 / 字符串
    /// 交回 `Vm::arith`，报错文案与逐行解释逐字一致。
    fn column_update_arith(
        &mut self,
        op: rua_bytecode::Op,
        cur: &Value,
        arg: &Value,
        f: &rua_bytecode::Function,
        ip: usize,
    ) -> Result<Value, RuaError> {
        if let (Value::Int(x), Value::Int(y)) = (cur, arg) {
            if let Some(v) = int_arith(op, *x, *y) {
                return Ok(Value::Int(v));
            }
        }
        self.arith(op, cur, arg, f, ip)
    }

    /// `column` 的方法。和 `array_method` 同一个位置（VM 里，不进宿主方法表）。
    ///
    /// 只有五个方法在列上直接实现：`len` / `push` / `to_array` / `map`（且**仅当**
    /// 闭包是"只读一个字段"）/ `update`（单字段就地更新，认不出形状时逐行写回）。
    /// 其它一律先 `to_array()` 再交给 `array_method` ——
    /// 语义与行式数组逐位相同，代价是先把行拼出来。这条兜底必须存在：
    /// "能写什么"不该取决于容器是行还是列。
    pub(crate) fn column_method(
        &mut self,
        frame_base: usize,
        a: usize,
        argc: usize,
        name: rua_core::span::SymbolId,
        unit: &rua_bytecode::Unit,
        f: &rua_bytecode::Function,
        ip: usize,
    ) -> Result<Value, RuaError> {
        let base = frame_base + a + 1;
        let Value::Column(r) = self.stack[base].clone() else {
            return Err(self.err(f, ip, ErrorKind::TypeMismatch, "column methods need a column"));
        };
        let who = unit.symbol(name);

        let want: (usize, usize) = match who {
            "len" | "to_array" => (0, 0),
            "push" | "map" | "filter" | "for_each" | "sort_by" | "update" => (1, 1),
            "reduce" => (2, 2),
            "sort" => (0, 1),
            "flat_map" => (1, 1),
            other => {
                return Err(self.err(
                    f,
                    ip,
                    ErrorKind::FieldNotFound,
                    format!(
                        "column has no method `{other}` (available: len / push / to_array / map / filter / for_each / update / sort / sort_by / flat_map / reduce)"
                    ),
                ));
            }
        };
        if argc < want.0 || argc > want.1 {
            let asked = if want.0 == want.1 {
                format!("{} argument(s)", want.0)
            } else {
                format!("{}..{} arguments", want.0, want.1)
            };
            return Err(self.err(
                f,
                ip,
                ErrorKind::Arity,
                format!("`column.{who}` takes {asked}, got {argc}"),
            ));
        }

        match who {
            "len" => Ok(Value::Int(
                self.columns.get(r).map(|c| c.rows()).unwrap_or(0) as i64,
            )),
            "push" => {
                let v = self.stack[base + 1].clone();
                self.column_push(r, v, f, ip)?;
                Ok(Value::None)
            }
            "to_array" => Ok(self.column_to_array(r)),
            "map" => {
                // 列式快路径：闭包恰好是"读一个字段"（`|p| p.hp`），而那个字段
                // 就在这一列里 —— 直接把整列拷出来当结果。一个对象都不造。
                let fv = self.stack[base + 1].clone();
                if let Some((idx, ups)) = self.callable_of(&fv) {
                    if ups.is_empty() {
                        if let Some(field) = self.column_field_of_plan(unit, idx, r) {
                            if let Some(vals) = self.column_map_field(r, field) {
                                self.fused_runs += 1;
                                return Ok(Value::Array(self.alloc_array(vals)));
                            }
                        }
                    }
                }
                self.column_to_array_then(r, frame_base, a, argc, name, unit, f, ip)
            }
            "update" => self.column_update(r, base, unit, f, ip),
            // 其余全部落到"先拼成数组再走原路"。
            _ => self.column_to_array_then(r, frame_base, a, argc, name, unit, f, ip),
        }
    }

    /// 把列临时换成数组塞回接收者槽，跑完 `array_method` 再换回来。
    ///
    /// 换回是必须的：脚本手里那个 `column` 变量仍是同一个引用，方法不该
    /// 悄悄把它的类型改掉。
    fn column_to_array_then(
        &mut self,
        r: GcRef,
        frame_base: usize,
        a: usize,
        argc: usize,
        name: rua_core::span::SymbolId,
        unit: &rua_bytecode::Unit,
        f: &rua_bytecode::Function,
        ip: usize,
    ) -> Result<Value, RuaError> {
        let base = frame_base + a + 1;
        let keep = self.stack[base].clone();
        self.stack[base] = self.column_to_array(r);
        let out = self.array_method(frame_base, a, argc, name, unit, f, ip);
        self.stack[base] = keep;
        out
    }

    /// 这份融合计划是不是"只读一个字段"，那个字段在这一列里是第几列。
    ///
    /// 条件很窄：**一条**步骤、就是字段读、且整批结果取那一步。多一步、
    /// 或者带算术，就不是"整列拷走"能表达的，交给 `to_array` 兜底。
    fn column_field_of_plan(
        &mut self,
        unit: &rua_bytecode::Unit,
        idx: usize,
        r: GcRef,
    ) -> Option<usize> {
        let plan = self.fused_plan(unit, idx)?;
        if plan.steps.len() != 1 || plan.result != Some(0) {
            return None;
        }
        let rua_bytecode::fuse::Step::Field(fld) = &plan.steps[0] else {
            return None;
        };
        let desc = self.columns.get(r)?.desc;
        desc.fields
            .iter()
            .position(|x| x.name == rua_core::span::SymbolId(fld.sym))
    }
}

fn stale(what: &str) -> RuaError {
    RuaError::new(
        ErrorKind::HostError,
        format!("the {what} reference is stale"),
        Span::empty(),
    )
}

/// 计划里的 `Arg` → 这一趟 `update` 预先解析好的值。
fn arg_of(args: &[(Arg, Value)], a: Arg) -> Value {
    args.iter()
        .find(|(k, _)| *k == a)
        .map(|(_, v)| v.clone())
        .unwrap_or(Value::None)
}

/// 字段名下标 → 这一列里的列号（`desc.fields` 的下标）。
fn field_ci(desc: &ClassDescriptor, sym: u32) -> Result<usize, RuaError> {
    let sym = rua_core::span::SymbolId(sym);
    desc.fields
        .iter()
        .position(|x| x.name == sym)
        .ok_or_else(|| {
            RuaError::new(
                ErrorKind::FieldNotFound,
                "field not found on this column".to_string(),
                Span::empty(),
            )
        })
}

/// 准备在行循环里执行的一条动作：列号与实参都已解析好。
struct PrepAction {
    ci: usize,
    value: UpdateValue,
    arg: Value,
}

/// 行循环里直接执行的动作形态。
///
/// `Assign` / `ArithInt` 是热路径：字段号和整数右值已经解析好，行循环里
/// 只做一次 `Value::Int` 检查 + checked 算术 + 写回。`Slow` 是形态不认识的
/// 动作（非整数实参、非五则算术），落回 `apply_action_row` 走完整语义。
enum FastAction {
    Assign { ci: usize, value: Value },
    ArithInt { ci: usize, op: ArithKind, rhs: i64 },
    Slow(PrepAction),
}

/// 把计划里的一组动作解析成 `FastAction`。
fn compile_actions(
    actions: &[rua_bytecode::fuse::UpdateAction],
    desc: &ClassDescriptor,
    args: &[(Arg, Value)],
) -> Result<Vec<FastAction>, RuaError> {
    actions
        .iter()
        .map(|a| {
            let ci = field_ci(desc, a.sym)?;
            let arg = arg_of(args, a.value.arg());
            Ok(match a.value {
                UpdateValue::Assign(_) => FastAction::Assign { ci, value: arg },
                UpdateValue::Arith { op, .. } => match (ArithKind::from_op(op), &arg) {
                    (Some(kind), Value::Int(y)) => FastAction::ArithInt {
                        ci,
                        op: kind,
                        rhs: *y,
                    },
                    _ => FastAction::Slow(PrepAction {
                        ci,
                        value: a.value,
                        arg,
                    }),
                },
            })
        })
        .collect()
}

/// 行循环里的条件形态：字段 → 列号，标量 → 已解析的 `Value`，
/// 算术保留成节点树（求值见 `eval_prep_value`）；`&&`/`||` 保留短路结构。
enum PrepCond {
    Cmp {
        lhs: PrepValue,
        op: rua_bytecode::Op,
        rhs: PrepValue,
    },
    BoolCol(usize),
    Not(Box<PrepCond>),
    And(Box<PrepCond>, Box<PrepCond>),
    Or(Box<PrepCond>, Box<PrepCond>),
}

/// 条件里一侧的预解析形态。
enum PrepValue {
    Col(usize),
    Val(Value),
    Arith {
        op: rua_bytecode::Op,
        lhs: Box<PrepValue>,
        rhs: Box<PrepValue>,
    },
}

/// 比较符的紧凑形态：编译程序时把 `Op` 收窄成 6 选 1，热路径 match 更小。
#[derive(Clone, Copy)]
enum CmpKind {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl CmpKind {
    #[inline]
    fn from_op(op: rua_bytecode::Op) -> Option<Self> {
        Some(match op {
            rua_bytecode::Op::Eq => CmpKind::Eq,
            rua_bytecode::Op::Ne => CmpKind::Ne,
            rua_bytecode::Op::Lt => CmpKind::Lt,
            rua_bytecode::Op::Le => CmpKind::Le,
            rua_bytecode::Op::Gt => CmpKind::Gt,
            rua_bytecode::Op::Ge => CmpKind::Ge,
            _ => return None,
        })
    }

    #[inline(always)]
    fn test(self, a: i64, b: i64) -> bool {
        match self {
            CmpKind::Eq => a == b,
            CmpKind::Ne => a != b,
            CmpKind::Lt => a < b,
            CmpKind::Le => a <= b,
            CmpKind::Gt => a > b,
            CmpKind::Ge => a >= b,
        }
    }
}

/// 五则算术的紧凑形态（条件里和动作里共用）。
#[derive(Clone, Copy)]
enum ArithKind {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
}

impl ArithKind {
    #[inline]
    fn from_op(op: rua_bytecode::Op) -> Option<Self> {
        Some(match op {
            rua_bytecode::Op::Add => ArithKind::Add,
            rua_bytecode::Op::Sub => ArithKind::Sub,
            rua_bytecode::Op::Mul => ArithKind::Mul,
            rua_bytecode::Op::Div => ArithKind::Div,
            rua_bytecode::Op::Rem => ArithKind::Rem,
            _ => return None,
        })
    }

    #[inline]
    fn to_op(self) -> rua_bytecode::Op {
        match self {
            ArithKind::Add => rua_bytecode::Op::Add,
            ArithKind::Sub => rua_bytecode::Op::Sub,
            ArithKind::Mul => rua_bytecode::Op::Mul,
            ArithKind::Div => rua_bytecode::Op::Div,
            ArithKind::Rem => rua_bytecode::Op::Rem,
        }
    }

    #[inline(always)]
    fn checked(self, x: i64, y: i64) -> Option<i64> {
        match self {
            ArithKind::Add => x.checked_add(y),
            ArithKind::Sub => x.checked_sub(y),
            ArithKind::Mul => x.checked_mul(y),
            ArithKind::Div if y != 0 => x.checked_div(y),
            ArithKind::Rem if y != 0 => x.checked_rem(y),
            _ => None,
        }
    }
}

/// 条件快路径程序的终止目标（真实指令下标之外的哨兵）。
const TGT_TRUE: u32 = u32::MAX;
const TGT_FALSE: u32 = u32::MAX - 1;
/// 编译期占位：发射完左子式后回填成"下一条指令"的下标。
const TGT_NEXT: u32 = u32::MAX - 2;

/// 条件里"直接可算"的一侧：一个整数列或一个已解析的整数常量。
#[derive(Clone, Copy)]
enum FlatVal {
    Col(usize),
    Int(i64),
}

/// 条件里一侧表达式的扁平形态。
///
/// 只收一层算术（`字段 op 字段/常量`，其中常量表达式已在编译期折叠）；
/// 再深的嵌套（如 `(p.hp - p.mp) * 2`）返回 `None`，这一行回退慢路径。
#[derive(Clone, Copy)]
enum FlatExpr {
    Val(FlatVal),
    Arith {
        op: ArithKind,
        lhs: FlatVal,
        rhs: FlatVal,
    },
}

/// 一次原子判定（一条比较或一个 bool 字段）。
#[derive(Clone, Copy)]
enum FlatAtom {
    Cmp {
        lhs: FlatExpr,
        cmp: CmpKind,
        rhs: FlatExpr,
    },
    BoolCol(usize),
    /// 非整数 / 不支持的形态：这一行交回递归慢路径。
    Slow,
}

/// 扁平条件程序里的一条"测试 + 跳转"。
///
/// 和字节码式解释器不同，这里每个元素就是一次完整原子判定（不是栈指令），
/// 没有每步 switch 指令种类的代价；`t` / `f` 是直接跳转目标。
struct TestAtom {
    atom: FlatAtom,
    t: u32,
    f: u32,
}

/// 一条臂编译好的条件程序。
///
/// - `Single`：单原子（可带一层 `!`）直接判，无列表循环 / 跳转；
/// - `And2` / `Or2`：最热门的 `A && B` / `A || B`，两个原子内联短路；
/// - `Multi`：更深的组合，走原子测试 + 跳转列表。
enum CondProgram {
    Single { atom: FlatAtom, negate: bool },
    And2 {
        l: FlatAtom,
        lneg: bool,
        r: FlatAtom,
        rneg: bool,
    },
    Or2 {
        l: FlatAtom,
        lneg: bool,
        r: FlatAtom,
        rneg: bool,
    },
    Multi(Vec<TestAtom>),
}

/// 条件快路径的三态结果：真 / 假 / 需要慢路径。
/// `Slow` 一律回到原 `eval_cond` 重新判这一行，报错与语义由它兜底。
#[derive(Clone, Copy, PartialEq, Eq)]
enum CondFast {
    True,
    False,
    Slow,
}

/// 回填左侧子式里尚未解析的 `TGT_NEXT` 目标（范围只到当前程序尾）。
fn patch_next(tests: &mut [TestAtom], from: usize, to: u32) {
    for test in &mut tests[from..] {
        if test.t == TGT_NEXT {
            test.t = to;
        }
        if test.f == TGT_NEXT {
            test.f = to;
        }
    }
}

/// 把条件一侧的表达式收成 `FlatExpr`；无法收窄则 `None`（走慢路径）。
fn flat_val(v: &PrepValue) -> Option<FlatVal> {
    match v {
        PrepValue::Col(ci) => Some(FlatVal::Col(*ci)),
        PrepValue::Val(Value::Int(x)) => Some(FlatVal::Int(*x)),
        _ => None,
    }
}

fn flat_expr(v: &PrepValue) -> Option<FlatExpr> {
    match v {
        PrepValue::Col(ci) => Some(FlatExpr::Val(FlatVal::Col(*ci))),
        PrepValue::Val(Value::Int(x)) => Some(FlatExpr::Val(FlatVal::Int(*x))),
        PrepValue::Val(_) => None,
        PrepValue::Arith { op, lhs, rhs } => {
            let kind = ArithKind::from_op(*op)?;
            let l = flat_val(lhs)?;
            let r = flat_val(rhs)?;
            match (l, r) {
                (FlatVal::Int(a), FlatVal::Int(b)) => {
                    // 常量折叠；溢出的交给慢路径去报错。
                    kind.checked(a, b).map(|x| FlatExpr::Val(FlatVal::Int(x)))
                }
                (l, r) => Some(FlatExpr::Arith { op: kind, lhs: l, rhs: r }),
            }
        }
    }
}

#[inline(always)]
fn flat_val_int(v: FlatVal, cols: &[Vec<Value>], row: usize) -> Option<i64> {
    match v {
        FlatVal::Int(x) => Some(x),
        FlatVal::Col(ci) => match &cols[ci][row] {
            Value::Int(x) => Some(*x),
            _ => None,
        },
    }
}

#[inline(always)]
fn eval_flat_expr(e: &FlatExpr, cols: &[Vec<Value>], row: usize) -> Option<i64> {
    match *e {
        FlatExpr::Val(v) => flat_val_int(v, cols, row),
        FlatExpr::Arith { op, lhs, rhs } => {
            let l = flat_val_int(lhs, cols, row)?;
            let r = flat_val_int(rhs, cols, row)?;
            op.checked(l, r)
        }
    }
}

#[inline(always)]
fn eval_flat_atom(atom: &FlatAtom, cols: &[Vec<Value>], row: usize) -> Option<bool> {
    match atom {
        FlatAtom::Cmp { lhs, cmp, rhs } => {
            let l = eval_flat_expr(lhs, cols, row)?;
            let r = eval_flat_expr(rhs, cols, row)?;
            Some(cmp.test(l, r))
        }
        FlatAtom::BoolCol(ci) => match &cols[*ci][row] {
            Value::Bool(b) => Some(*b),
            _ => None,
        },
        FlatAtom::Slow => None,
    }
}

/// 把一个原子条件（Cmp / BoolCol）编译成 `FlatAtom`。
fn compile_atom(cond: &PrepCond) -> FlatAtom {
    match cond {
        PrepCond::Cmp { lhs, op, rhs } => {
            let Some(cmp) = CmpKind::from_op(*op) else {
                return FlatAtom::Slow;
            };
            let (Some(lhs), Some(rhs)) = (flat_expr(lhs), flat_expr(rhs)) else {
                return FlatAtom::Slow;
            };
            FlatAtom::Cmp { lhs, cmp, rhs }
        }
        PrepCond::BoolCol(ci) => FlatAtom::BoolCol(*ci),
        // Not / And / Or 由 emit_cond 展开成多条 TestAtom，不会走到这里。
        _ => FlatAtom::Slow,
    }
}

/// 把条件树编译成扁平"原子测试 + 跳转"程序。
/// `And` / `Or` 通过跳转线程保持短路：右侧未求值时不会执行它的 Slow。
fn emit_cond(cond: &PrepCond, t: u32, f: u32, tests: &mut Vec<TestAtom>) {
    match cond {
        PrepCond::Cmp { .. } | PrepCond::BoolCol(_) => {
            tests.push(TestAtom {
                atom: compile_atom(cond),
                t,
                f,
            });
        }
        PrepCond::Not(inner) => emit_cond(inner, f, t, tests),
        PrepCond::And(l, r) => {
            let start_l = tests.len();
            emit_cond(l, TGT_NEXT, f, tests);
            let mid = tests.len() as u32;
            patch_next(tests, start_l, mid);
            emit_cond(r, t, f, tests);
        }
        PrepCond::Or(l, r) => {
            let start_l = tests.len();
            emit_cond(l, t, TGT_NEXT, tests);
            let mid = tests.len() as u32;
            patch_next(tests, start_l, mid);
            emit_cond(r, t, f, tests);
        }
    }
}

#[inline(always)]
fn eval_cond_prog(cols: &[Vec<Value>], row: usize, prog: &CondProgram) -> CondFast {
    match prog {
        CondProgram::Single { atom, negate } => match eval_flat_atom(atom, cols, row) {
            Some(b) => {
                if b != *negate {
                    CondFast::True
                } else {
                    CondFast::False
                }
            }
            None => CondFast::Slow,
        },
        CondProgram::And2 { l, lneg, r, rneg } => match eval_flat_atom(l, cols, row) {
            None => CondFast::Slow,
            Some(b) => {
                if b == *lneg {
                    return CondFast::False; // 左假短路，不求值右边
                }
                match eval_flat_atom(r, cols, row) {
                    None => CondFast::Slow,
                    Some(rb) => {
                        if rb != *rneg {
                            CondFast::True
                        } else {
                            CondFast::False
                        }
                    }
                }
            }
        },
        CondProgram::Or2 { l, lneg, r, rneg } => match eval_flat_atom(l, cols, row) {
            None => CondFast::Slow,
            Some(b) => {
                if b != *lneg {
                    return CondFast::True; // 左真短路，不求值右边
                }
                match eval_flat_atom(r, cols, row) {
                    None => CondFast::Slow,
                    Some(rb) => {
                        if rb != *rneg {
                            CondFast::True
                        } else {
                            CondFast::False
                        }
                    }
                }
            }
        },
        CondProgram::Multi(tests) => eval_cond_atoms(cols, row, tests),
    }
}

/// 把单原子的条件（`Cmp` / `BoolCol`，可包一层 `!`）识别出来。
fn single_atom(cond: &PrepCond) -> Option<(FlatAtom, bool)> {
    match cond {
        PrepCond::Cmp { .. } | PrepCond::BoolCol(_) => Some((compile_atom(cond), false)),
        PrepCond::Not(inner)
            if matches!(
                inner.as_ref(),
                PrepCond::Cmp { .. } | PrepCond::BoolCol(_)
            ) =>
        {
            Some((compile_atom(inner), true))
        }
        _ => None,
    }
}

/// 把一条臂的条件树收成 `CondProgram`。
fn compile_cond_prog(cond: &PrepCond) -> CondProgram {
    match cond {
        PrepCond::And(l, r) => {
            if let (Some((la, ln)), Some((ra, rn))) = (single_atom(l), single_atom(r)) {
                return CondProgram::And2 {
                    l: la,
                    lneg: ln,
                    r: ra,
                    rneg: rn,
                };
            }
        }
        PrepCond::Or(l, r) => {
            if let (Some((la, ln)), Some((ra, rn))) = (single_atom(l), single_atom(r)) {
                return CondProgram::Or2 {
                    l: la,
                    lneg: ln,
                    r: ra,
                    rneg: rn,
                };
            }
        }
        _ => {}
    }
    let mut tests = Vec::new();
    emit_cond(cond, TGT_TRUE, TGT_FALSE, &mut tests);
    // 单原子条件（绝大多数 `if p.hp > 0`）直接收成一条，
    // 行循环里不跑测试列表、不查跳转目标。
    if tests.len() == 1 && (tests[0].t == TGT_TRUE || tests[0].t == TGT_FALSE) {
        CondProgram::Single {
            atom: tests[0].atom,
            negate: tests[0].t == TGT_FALSE,
        }
    } else {
        CondProgram::Multi(tests)
    }
}

/// 非递归地跑一个条件程序：每个元素是一次原子判定，直接跳到 `t` / `f`。
/// 热路径不调用递归函数、不返回大 `Result`；原子形态（字段/常量/列号）
/// 整个计划内固定，分支预测器每一行都走同一条路径。
#[inline(always)]
fn eval_cond_atoms(cols: &[Vec<Value>], row: usize, tests: &[TestAtom]) -> CondFast {
    let mut pc: usize = 0;
    loop {
        let test = &tests[pc];
        let Some(ok) = eval_flat_atom(&test.atom, cols, row) else {
            return CondFast::Slow;
        };
        pc = if ok { test.t } else { test.f } as usize;
        if pc == TGT_TRUE as usize {
            return CondFast::True;
        }
        if pc == TGT_FALSE as usize {
            return CondFast::False;
        }
    }
}

/// 整数算术的 checked 快路；溢出的上界、除零、以及非整数返回 `None`，
/// 由调用方落到 `Vm::arith`（报错与解释器是同一份代码）。
fn int_arith(op: rua_bytecode::Op, x: i64, y: i64) -> Option<i64> {
    ArithKind::from_op(op)?.checked(x, y)
}

/// `PrepValue` 是"直接取值的整数"时的快路取数（字段格 / 已解析标量）。
fn prep_int_value(cols: &[Vec<Value>], row: usize, v: &PrepValue) -> Option<i64> {
    match v {
        PrepValue::Col(ci) => match &cols[*ci][row] {
            Value::Int(x) => Some(*x),
            _ => None,
        },
        PrepValue::Val(Value::Int(x)) => Some(*x),
        _ => None,
    }
}

fn prep_value(
    v: &CondValue,
    desc: &ClassDescriptor,
    args: &[(Arg, Value)],
) -> Result<PrepValue, RuaError> {
    Ok(match v {
        CondValue::Field(sym) => PrepValue::Col(field_ci(desc, *sym)?),
        CondValue::Scalar(a) => PrepValue::Val(arg_of(args, *a)),
        CondValue::Arith { op, lhs, rhs } => PrepValue::Arith {
            op: *op,
            lhs: Box::new(prep_value(lhs, desc, args)?),
            rhs: Box::new(prep_value(rhs, desc, args)?),
        },
    })
}

fn prep_cond(
    cond: &UpdateCond,
    desc: &ClassDescriptor,
    args: &[(Arg, Value)],
) -> Result<PrepCond, RuaError> {
    Ok(match cond {
        UpdateCond::Cmp { lhs, op, rhs, .. } => PrepCond::Cmp {
            lhs: prep_value(lhs, desc, args)?,
            op: *op,
            rhs: prep_value(rhs, desc, args)?,
        },
        UpdateCond::BoolField(sym) => PrepCond::BoolCol(field_ci(desc, *sym)?),
        UpdateCond::Not(inner) => PrepCond::Not(Box::new(prep_cond(inner, desc, args)?)),
        UpdateCond::And(l, r) => PrepCond::And(
            Box::new(prep_cond(l, desc, args)?),
            Box::new(prep_cond(r, desc, args)?),
        ),
        UpdateCond::Or(l, r) => PrepCond::Or(
            Box::new(prep_cond(l, desc, args)?),
            Box::new(prep_cond(r, desc, args)?),
        ),
    })
}
