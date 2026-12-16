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

    /// 列式就地字段更新（`c.update(|p| { p.hp = p.hp - d })`）。
    ///
    /// 闭包形状能进 `fuse::analyze_update` 时走**列内核**：直接改这一条
    /// `Vec<Value>`，不造对象、不进解释器。算术交回 `Vm::arith`（整数只加一条
    /// 快路），溢出 / 除零 / 字符串拼接的语义与逐行解释是同一份代码。
    ///
    /// 认不出的形状回退 `column_update_rows`（逐行拼对象 → 跑闭包 → 写回列），
    /// 语义等价。快路径失败的**唯一**动静是 `fused_runs` 不加一。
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
            if plan.captures_needed() <= ups.len() {
                if let Some(ci) = self.column_field_index(r, plan.sym) {
                    let arg = match plan.value.arg() {
                        rua_bytecode::fuse::Arg::Const(k) => {
                            let Some(func) = unit.functions.get(idx) else {
                                return Err(stale("function"));
                            };
                            Some(self.const_value(func, k)?)
                        }
                        rua_bytecode::fuse::Arg::Capture(k) => {
                            ups.get(k as usize).cloned()
                        }
                    };
                    if let Some(arg) = arg {
                        self.column_update_field(r, ci, plan.value, &arg, f, ip)?;
                        self.fused_runs += 1;
                        return Ok(Value::None);
                    }
                }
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

    /// 字段名 → 这一列里的列号（`desc.fields` 的下标）。
    fn column_field_index(&self, r: GcRef, sym: u32) -> Option<usize> {
        let desc = self.columns.get(r)?.desc;
        desc.fields
            .iter()
            .position(|x| x.name == rua_core::span::SymbolId(sym))
    }

    /// 列内核：把第 `ci` 列按计划整条改掉。
    fn column_update_field(
        &mut self,
        r: GcRef,
        ci: usize,
        value: rua_bytecode::fuse::UpdateValue,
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
            rua_bytecode::fuse::UpdateValue::Assign(_) => {
                for v in vals.iter_mut() {
                    *v = arg.clone();
                }
                Ok(())
            }
            rua_bytecode::fuse::UpdateValue::Arith { op, .. } => {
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
            let out = match op {
                rua_bytecode::Op::Add => x.checked_add(*y),
                rua_bytecode::Op::Sub => x.checked_sub(*y),
                rua_bytecode::Op::Mul => x.checked_mul(*y),
                rua_bytecode::Op::Div if *y != 0 => x.checked_div(*y),
                rua_bytecode::Op::Rem if *y != 0 => x.checked_rem(*y),
                _ => None,
            };
            if let Some(v) = out {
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
