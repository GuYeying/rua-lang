# ADR-094 `column.update`：列的就地字段更新（含批量条件分支）

## 1. 背景

ADR-090 给 `column<P>` 定了语义：**读一行是拷贝，改它不回写**。这让整批
*读* 一个字段降到了个位数 ns/元素（`c.map(|p| p.hp)` 3.7–5 ns），
但整批 *写* 一个字段没有对应的高效写法：

- `c.for_each(|p| { p.hp = p.hp - 10 })` 走 `to_array()` 兜底，改的是临时
  行拷贝，**写回静默无效**（不是 bug，是"读一行是拷贝"的延伸，但很容易踩）。
- `c.map(|p| p.hp - 10)` 更不行：行拼出来再逐元素解释、结果还是新数组，
  而且要自己写回 `c[i]`。
- 脚本侧 `impl` 方法（`p.hit(d)`）进不了融合计划（`fused_applicable` 对
  脚本同名 `impl` 直接拒绝，防止宿主方法表顶替脚本实现）。

用户的对象池场景（整批重置 / 减血 / 恢复 / 乘系数 / 夹紧 / 按类型分派）需要的
正是这个形状：

```rua
c.update(|p: P| { p.hp = 100 });          // 重置
c.update(|p: P| { p.hp = p.hp - d });      // 减血（d 是捕获）
c.update(|p: P| { p.hp -= d });            // 复合赋值脱糖后同形
c.update(|p: P| { p.hp = p.hp * 2 });      // 乘系数
// 批量条件分支（同一趟逐行判、只改命中的行）
c.update(|p: P| { if p.hp > 100 { p.hp = 100 } else if p.hp < 0 { p.hp = 0 } });
c.update(|p: P| {
    match p.kind {
        1 => { p.hp = p.hp - d },
        2 => { p.hp = 100 },
        _ => { p.hp = 0 },
    }
});
c.update(|p: P| { if p.hp <= 0 { p.hp = 0; p.alive = false; } });
```

## 2. 决策

给 `column<P>` 加 `update(f)`：**把闭包对一行字段的改动整批写回列**。
和 `for_each` 的区别写清楚：`for_each` 给的是行拷贝（写不回），
`update` 的语义就是"改列"，快路径与回退都必须写回。

### 2.1 识别的形状（运行期判定，纯函数 `fuse::analyze_update`）

对 `__lambda_N` 的字节码做一次很小的抽象解释（`UpdateParser`，槽的抽象值
`Sym::{Elem, Scalar(Arg), Field(sym), Arith, Cmp, Not, NoneVal, Unknown}`），认：

```text
无条件更新（Action）
  Move        a, r0                  ; 接收者别名（可选）
  GetFieldDyn cur, (r0 | a)          ; 仅算术更新：读字段本身
  LoadConst   t, #k                  ; 操作数：常量
  LoadBool    t, true/false          ; 操作数：布尔字面量（不进常量池）
  Move        t, rCapture            ; 或者捕获槽（操作数快路径允许直接引用捕获槽）
  Add/Sub/Mul/Div/Rem d, cur, t      ; 一条二元算术（字段必须在左）
  SetFieldDyn a, (t | d)             ; 写回同一字段

条件分支（Branch；if / else / else-if / 连续 if / match 字面量臂 同一套结构）
  [Move a, r0;] GetFieldDyn cur, (r0 | a)
  [LoadConst t, #k | LoadBool | Move t, cap | GetFieldDyn rhs, r0]
  Add/Sub/Mul/Div/Rem e, x, y        ; 条件里的算术（可嵌套，如 `p.hp - d * 2`）
  Eq/Ne/Lt/Le/Gt/Ge c, cur, t        ; 两侧可以是 字段 / 常量 / 捕获 / 算术任意组合
  Not c, cur                         ; `!` 取反
  JumpIf c -> merge ; JumpIfNot c -> merge   ; `||` / `&&` 的短路跳转（见下）
  JumpIfNot c -> else                ; 分支终点（target-1 是 then 段收尾 Jump）
    <then 段：零到多条 Action>
    Jump -> end
  else:                              ; 空 / 一组 Action / 另一个 if（摊成 else-if 臂）
    ...
  end:
  段末 Move / LoadNone / CheckType / Return 收尾（值合并跳转指向 end 的 Jump 跳过）
```

**短路条件的字节码形态**（对 `&&` / `||` 做符号合并）：

```text
a && b:  <求值 a → rX>; JumpIfNot rX -> M; <求值 b → rX>; M: <用 rX ...>
a || b:  <求值 a → rX>; JumpIf     rX -> M; <求值 b → rX>; M: <用 rX ...>
```

`JumpIfNot` 的目标前一条不是 `Op::Jump` 时，它是 `&&` 的中段跳转而不是分支
终点：记下左值挂到 `pending` 栈，继续顺序扫右边的求值，到合并点 M 时把槽里
的右值和左值合成 `Sym::And`；`JumpIf` 同理合成 `Sym::Or`。合并按 LIFO 进行
（`a && b && c` 从里往外合成），因此任意 `&&`/`||`/`!` 嵌套、以及括号分组都会
被还原成对应的 `And`/`Or`/`Not` 树。比较两侧都允许是常量/捕获（如
`d != 0 && p.hp / d > 0` 里的 `d != 0` 守卫）。算术在 `CondValue::Arith` 里
按“字段 / 常量 / 捕获 / 算术”递归成表达式树，嵌套深度上限 16，超过就回退。

计划数据结构（`rua_bytecode::fuse`）：

- `UpdatePlan { steps: Vec<UpdateStep> }`：按顺序执行的步骤列表；
- `UpdateStep::Action(UpdateAction)`；
- `UpdateStep::Branch(UpdateBranch { arms: Vec<UpdateArm>, otherwise: Vec<UpdateAction>, ip })`
  —— `if / else if / else` 链和 `match` 字面量臂（lowering 成 Eq 比较链 + `_` 兜底）
  都摊平成这同一个"顺序试探臂 + otherwise"结构；
- `UpdateArm { cond: UpdateCond, actions: Vec<UpdateAction> }`（空 = 空分支）；
- `UpdateAction { sym: u32, value: UpdateValue, ip: u32 }`；
- `UpdateCond::{Cmp { lhs: CondValue, op, rhs: CondValue, ip }, BoolField(sym),
  Not(Box<UpdateCond>), And(Box, Box), Or(Box, Box)}`；
- `CondValue::{Field(u32), Scalar(Arg), Arith { op, lhs: Box<CondValue>, rhs: Box<CondValue> }}`；
- `UpdateValue::Assign(Arg)` / `UpdateValue::Arith { op, arg }`。

`Arg`（ADR-088 的 `Const(u32) / Capture(u8)`）新增 `Bool(bool)`：`LoadBool` 直接
带布尔值、不进常量池；`Fused` 侧也同步认它（否则某个调用实参是 bool 字面量会漏）。
`UpdatePlan` 提供 `captures_needed()` / `args()` / `fields()` / `describe()`，
判定与执行是两份纯数据，无代码生成。

**和白名单无关**：判定只看字节码形状，不查宿主方法表，也不要求元素是句柄。

### 2.2 为什么单独一份计划，不塞进 `Fused`

`Fused` 的语义是"每元素算出一个值，按收集方式拼结果"（`map` / `filter` /
`for_each` / `sort_by` / `flat_map` / `reduce`）。`update` 的闭包不返回值、
只写字段；塞进去会让既有判定变形（`disasm` 会把写字段闭包报成"可融合
map"，`for_each` 也可能误入写字段路径）。所以 `fuse.rs` 里并存两份判定：

- `analyze(&Function) -> Result<Fused, &'static str>`（原样不动）；
- `analyze_update(&Function) -> Result<UpdatePlan, &'static str>`。

`Vm` 侧也分两张缓存：`fuse_cache` / `update_cache`（都是双向缓存，
"判否"也记住，判定不会每帧重算）。

### 2.3 执行：列内核 + 等价回退

`crates/rua-vm/src/column.rs`：

- **命中**（`column_update`）：
  1. 前置检查：`plan.captures_needed() <= ups.len()`，且 `plan.fields()` 引用的
     全部字段都在列的 `desc` 里（缺字段就回退，让解释器报原生错误）。
  2. `resolve_update_args`：把计划用到的 `Const / Capture / Bool` **每趟 update
     解析一次**成 `Value`（字符串常量只 intern 一次）。
  3. `run_update_plan`：
     - **单步 Action**：保留原来的整列紧循环 `column_update_field`（`Assign`
       整列填值；`Arith` 逐格走 `column_update_arith`），性能不变。
     - **多步 / Branch**：`std::mem::take` 把整组列搬出来（出错也放回，列不会
       留空），交给 `exec_update_steps`：
       - `Action` → `apply_action_col`（该列整列执行）；
       - `Branch` → 进每行循环前先把这一支**预解析**成两套形态：
         1. 慢路径兜底：`PrepCond`（字段→列号、`Arg`→已取好的 `Value`、算术→
            `PrepValue::Arith` 节点树、`&&`/`||` 保留结构）与 `Vec<PrepAction>`；
         2. **快路径**：`CondProgram`（把条件编成扁平的"原子测试 + 跳转"程序，
            见下）与 `Vec<FastAction>`（`Assign { ci, value }` /
            `ArithInt { ci, op, rhs }` / `Slow(PrepAction)`）。
         然后逐行循环 `0..rows`：按顺序试 `arms`，`eval_cond_prog` 返回三态
         `CondFast::{True, False, Slow}` 的小枚举（**热路径不再返回
         `Result<bool, RuaError>`、不调用递归函数**）；第一条成立（`True`，或
         `Slow` 时用原 `eval_cond` 递归树重判这一行）的执行它的 actions，否则
         执行 `otherwise`；动作在循环里直接执行 `FastAction`（整数算术：
         读 `Value::Int` + `ArithKind::checked` 写回，不克隆当前格），失败才
         落回 `apply_action_row` 走 `column_update_arith` 完整语义。

         **条件快路径（`CondProgram`）**：
         - 原子 `FlatAtom` 只有三种：整数比较 `Cmp { lhs, cmp, rhs }`、
           `BoolCol(ci)`、`Slow`。表达式 `FlatExpr` 收一层算术
           `字段/常量 op 字段/常量`；两侧都是已解析整数的子式（如 `d * 2`）
           在编译期折叠（折叠溢出/除零则返回 `None`，留给慢路径报原样的错）。
         - 编译成三种形态：`Single`（单原子，可带一层 `!`，直接判）、
           `And2` / `Or2`（最热门的 `A && B` / `A || B`，两个原子内联，保持
           短路——左边定胜负不碰右边，右边除零不触发）、`Multi`（更深的组合，
           原子测试带 `t` / `f` 跳转目标，`&&`/`||` 通过跳转线程保持短路）。
         - 任何原子返回 `None`（非整数、不支持的形态、checked 溢出/除零）或
           走到 `FlatAtom::Slow`，整行交回 `eval_cond` 递归树重判 —— 条件本身
           无副作用（只有字段读/算术/比较），重算安全，报错文案与解释器一致。
         - 慢路径 `eval_cond` 的既有语义不变：`And`/`Or` 短路、直接取值借值
           比较、整数六种快路、bool 字段非 bool 报
           `"a branch condition must be bool (Rua has no truthiness)"`。
  4. 命中后 `fused_runs += 1`。

  语义复用：整数算术走 checked 快路、溢出/除零/浮点/字符串交回 `Vm::arith`；
  整数比较走六种快路、其它交回 `Vm::compare`；bool 字段条件不是 `bool` 时报
  `"a branch condition must be bool (Rua has no truthiness)"`——与解释器
  `JumpIfNot` 逐字一致。
- **回退**（认不出的形状）：逐行 `column_row` 拼对象 → `run_nested` 跑闭包
  （捕获环境照常铺帧）→ `column_set_row` 写回整行。语义和快路径一致，只是慢；
  这是"能写什么不该取决于闭包形状"的兜底。

### 2.4 静态面与内建表

- `rua-analysis/src/types.rs`：`COLUMN_METHODS` 加 `update`；`update` 查
  "1 个实参 + 是函数"，返回 `Ty::None`（和 `for_each` 同一个约定）。
- `rua-compile/src/emit.rs`：`BUILTIN_METHODS` 预注册 `update`（否则符号表缺失）。
- `rua-vm/src/column.rs`：`column_method` 的 `want` 表加 `"update" => (1, 1)`。

### 2.5 可观测

- `vm.fused_runs`：命中列内核时加一（测试与宿主诊断信号）。
- `rua disasm`：`analyze` 判否时再试 `analyze_update`，命中就单独报
  `可融合（仅 column.update 就地更新）：<describe>`，例如
  `if hp <= 常量 { hp = 常量; alive = false }`、
  `if kind == 常量 { hp = hp - 常量 } else if kind == 常量 { hp = 常量 } else { hp = 常量 }`、
  `if hp > 常量 && mp > 常量 { hp = hp - 常量 }`、
  `if hp - 捕获#0 > 常量 { hp = hp - 常量 }`，
  并在末尾多一行 `列就地更新：N 个形状命中`；不归入"闭包融合"命中数。
  认不出的闭包在 `disasm` 里仍会给出不融合的理由（含"分支里还嵌了分支"这类）。

## 3. 基准（release，20 万行，`bench_fusion column_update`）

| 路径 | 每行 | 相对无条件内核 |
| :-- | --: | --: |
| `c.update(\|p\| { p.hp = p.hp - d })`（列内核，无条件） | **~7.5 ns** | 1× |
| `c.update(\|p\| { if p.hp > 0 { p.hp = p.hp - d } })`（列内核，单条件分支） | **~10–12 ns** | ~1.5× |
| `c.update(\|p\| { if p.hp > 0 && p.hp - d > 0 { p.hp = p.hp - d } })`（列内核，短路 + 算术条件） | **~15–17 ns** | **~2.2×** |
| 行式数组 `ps.for_each(\|p\| { p.hp = p.hp - d })`（共享对象、逐元素解释） | ~100–125 ns | ~15× |
| 行式数组 `ps.for_each(\|p\| { if p.hp > 0 { p.hp = p.hp - d } })` | ~145–195 ns | ~22× |
| `c.update(\|p\| { if p.hp > 0 { if p.hp > 1 { p.hp = p.hp - d } } })`（回退：嵌套 if，逐行拼对象 + 解释 + 写回） | ~357–440 ns | ~55× |

**条件快路径前后对照**（同一台机器、同一份脚本，临时拆分基准切换版本各跑
3 次取中位数，单位 ns/行，20 万行）：

| 场景 | 优化前 | 优化后 |
| :-- | --: | --: |
| 无条件 `p.hp = p.hp - d` | 7.6 | 7.5 |
| 单比较恒假 `if p.hp < 0 { ... }` | 10.9 | **6.5** |
| 单比较恒真 + 常量赋值 `if p.hp >= 0 { p.hp = 1 }` | 12.9 | **8.5** |
| `&&` 左假短路 `if p.hp < 0 && p.mp < 0 { ... }` | 16.0 | **6.6** |
| `&&` 两个比较都求值、整体恒假 | 23.7 | **11.0** |
| 字段-字段比较 `if p.hp < p.mp { ... }` | 12.9 | **9.0** |
| 单侧算术 `if p.hp - d < 0 { ... }` | 27.9 | **10.7** |
| 两侧算术 `if p.hp - d < p.mp - 1 { ... }` | 39.5 | **14.3** |
| `&&` 两比较真 + 常量赋值 | 23.9 | **12.2** |
| 单条件真 + 算术动作 `if p.hp >= 0 { p.hp = p.hp - d }` | 11.0 | **6.9** |
| `&&` + 算术动作 | 15.8 | **7.5** |
| bool 字段条件 + 算术动作 `if p.alive { p.hp = p.hp - d }` | 11.3 | **9.0** |
| 无条件常量赋值 `p.hp = 1`（未改动路径，噪声参照） | 0.9 | 1.0 |

原瓶颈是条件被当递归 AST 逐行解释：`eval_cond` 递归不可内联、每行一次真实
调用且返回含 `String` + `Vec<Frame>` 的大 `Result<bool, RuaError>`（sret 写栈），
单个最简单的恒假比较就要 ~11 ns/行，比整个无条件算术更新（~7.6 ns）还贵；
`&&` 每层再递归一次、`p.hp - d` 在条件里要走 `eval_prep_value` 递归并构造
`Value`。编译成扁平原子的"测试 + 跳转"程序后，热路径无递归、无大 `Result`、
无 `Value` 克隆，`Single` / `And2` / `Or2` 形态分支预测器每行走同一条路径。

机器负载漂移明显，绝对数有 ±10–20% 波动；`bench_fusion` 同轮对照里
短路+算术条件从 36–44 ns/行降到约 15–17 ns/行（中位数约 2.4×），
其余行式 / 回退路径未改动。

## 4. 边界 / 未做

- **能进内核**：
  - 无条件单字段赋值 / 算术（常量、捕获、bool 字面量；字段在左）；
  - 一次 `update` 里的多条无条件动作（多字段依次写）；
  - `if` / `if-else` / `if-else-if-else` 链、连续多个 `if`、空分支；
  - `match` 的整数字面量臂 + `_` 兜底（lowering 后是一条 Eq 比较链）；
  - 条件：字段/常量/捕获/简单算术之间的六种比较（如 `p.hp - d > 0`、
    `p.hp - d > p.mp + 1`、`p.hp - d * 2 > 0`、`0 < p.hp - d`）、bool 字段、
    `!` 取反、任意嵌套的短路 `&&` / `||`（含括号分组、`!(a || b)`、
    `a && b || c`，以及 `d != 0 && p.hp / d > 0` 这类标量守卫）；
  - 分支每一侧 0..N 条动作，可写不同字段、可分号连写。
- **回退逐行（语义等价，只是慢）**：
  - 分支里再嵌分支（"分支里还嵌了分支（嵌套 if 暂不支持）"）；
  - 条件里有函数/方法调用（`p.hp > zero()`）、链式访问（`p.sub.hp`，
    字段读的接收者不是元素本身）；
  - 条件里算术嵌套超过 16 层（防御性上限）；
  - 闭包里有 `return` 提前退出；
  - 跨字段赋值 `p.hp = p.mp`、字段在右的算术 `p.hp = k - p.hp`、
    字段作算术右操作数 `p.hp = p.hp - p.mp`；
  - 同一分支里嵌套两层以上的 `match` / 非字面量模式 / 带 guard。
- `for_each` 仍然给行拷贝、写不回列（与 `c[i]` 一致）；要写列用 `update`
  或 `c[i] = p`。
- **命中内核后按行回退到慢路径（仍写回，语义/报错一致，只是慢）**：
  - 条件里是非整数比较（浮点 / 字符串 / 结构体等）或非整数算术；
  - 条件算术超过一层（如 `(p.hp - p.mp) * 2`；`d * 2` 这类两侧都是
    已解析整数的会先常量折叠）；
  - 条件或动作里整数算术溢出 / 除零（快路径 checked 返回 `None`/失败 →
    慢路径交回 `Vm::arith` 报错）；
  - 动作右侧是非整数实参或非五则算术（`FastAction::Slow`）。
- **短路语义**：`&&` / `||` 在快路径里按短路求值（与解释器一致），右边
  被跳过时的除零/溢出不会触发；`And2`/`Or2` 直接提前返回，`Multi` 用跳转
  线程；慢路径由递归 `eval_cond` / 解释器执行，自然一致。
- 快路径报错位置指向 `c.update(...)` 调用行，回退报错指向闭包内指令行；
  错误种类与文案一致。
- 编译器、AOT 代码生成均未改动。

## 5. 测试

`crates/rua/tests/column_update.rs`（39 条）：

- 无条件内核：常量/捕获赋值、捕获减血、复合赋值 `-=`、乘法且不动其他字段、
  连续多次 update 叠加、一次 update 多字段多步、字符串拼接（走 `arith`）、
  空列无操作、溢出报错、除零报错。
- 条件分支内核：单 `if` 只改命中行、条件/分支都带捕获、`if-else`、`else-if`
  链夹紧、带最终 `else` 的 `else-if` 链、`match` 字面量臂 + `_`、字段-字段
  比较、连续两个 `if`、分支内多动作写不同字段、bool 字段 + `!`。
- 短路条件：`&&`、`||`、`a && b || c` 优先级、`!(a || b)`、bool 字段参与
  `&&`、以及 `d != 0 && p.hp / d > 0` / `d == 0 || p.hp / d > 0` 的短路不触发
  除零。
- 条件里的算术：左侧 `p.hp - d > 0`、两侧 `p.hp - d > p.mp + 1`、嵌套
  `p.hp - d * 2 > 0` 与标量在左 `0 < p.hp - d`。
- 快路径 → 慢路径的按行回退：字符串比较条件（`p.name == "hero"`）、两层嵌套
  算术 `(p.hp - p.mp) * 2 > 0`、条件里运行期溢出 `p.hp + max > 0`、常量折叠
  溢出 `p.hp > max + 1`（都要报 `outside the 64-bit integer range`）。
- 回退：嵌套 `if`、条件里有函数调用、跨字段赋值 `p.hp = p.mp`——都断言
  `fused_runs == 0` 且结果已写回列。
- 静态面：非函数实参、参数个数不对在分析期报错。