# ADR-094 `column.update`：列的就地字段更新

## 1. 背景

ADR-090 给 `column<P>` 定了语义：**读一行是拷贝，改它不回写**。这让整批
*读*一个字段降到了个位数 ns/元素（`c.map(|p| p.hp)` 3.7–5 ns），
但整批 *写* 一个字段没有对应的高效写法：

- `c.for_each(|p| { p.hp = p.hp - 10 })` 走 `to_array()` 兜底，改的是临时
  行拷贝，**写回静默无效**（不是 bug，是"读一行是拷贝"的延伸，但很容易踩）。
- `c.map(|p| p.hp - 10)` 更不行：行拼出来再逐元素解释、结果还是新数组，
  而且要自己写回 `c[i]`。
- 脚本侧 `impl` 方法（`p.hit(d)`）进不了融合计划（`fused_applicable` 对
  脚本同名 `impl` 直接拒绝，防止宿主方法表顶替脚本实现）。

用户的对象池场景（整批重置 / 减血 / 恢复 / 乘系数）需要的正是这个形状：

```rua
c.update(|p: P| { p.hp = 100 });          // 重置
c.update(|p: P| { p.hp = p.hp - d });      // 减血（d 是捕获）
c.update(|p: P| { p.hp -= d });            // 复合赋值脱糖后同形
c.update(|p: P| { p.hp = p.hp * 2 });      // 乘系数
```

## 2. 决策

给 `column<P>` 加 `update(f)`：**把闭包对一行字段的改动整批写回列**。
和 `for_each` 的区别写清楚：`for_each` 给的是行拷贝（写不回），
`update` 的语义就是"改列"，快路径与回退都必须写回。

### 2.1 识别的形状（运行期判定，纯函数 `fuse::analyze_update`）

对 `__lambda_N` 的字节码做一次很小的抽象解释，只认：

```text
Move        a, r0              ; 接收者别名（可选）
GetFieldDyn cur, (r0 | a)      ; 仅算术更新：读字段本身
LoadConst   t, #k              ; 操作数：常量
Move        t, rCapture        ; 或者捕获槽（操作数快路径也允许直接引用捕获槽）
Add/Sub/Mul/Div/Rem d, cur, t  ; 一条二元算术（字段必须在左）
SetFieldDyn a, (t | d)         ; 写回同一字段
LoadNone / Move / CheckType / Return
```

计划数据结构（`rua_bytecode::fuse::UpdatePlan`）：

- `sym`：写回的字段名符号（`SetFieldDyn` 的 `aux`）；
- `UpdateValue::Assign(Arg)`：`p.f = 常量/捕获`；
- `UpdateValue::Arith { op, arg }`：`p.f = p.f op 常量/捕获`。

`Arg` 复用 ADR-088 的 `Const(u32) / Capture(u8)`。

**和白名单无关**：判定只看字节码形状，不查宿主方法表，也不要求元素是句柄。

### 2.2 为什么单独一份计划，不塞进 `Fused`

`Fused` 的语义是"每元素算出一个值，按收集方式拼结果"（`map` / `filter` /
`for_each` / `sort_by` / `flat_map` / `reduce`）。`update` 的闭包不返回值、
只写一个字段；塞进去会让既有判定变形（`disasm` 会把写字段闭包报成"可融合
map"，`for_each` 也可能误入写字段路径）。所以 `fuse.rs` 里并存两份判定：

- `analyze(&Function) -> Result<Fused, &'static str>`（原样不动）；
- `analyze_update(&Function) -> Result<UpdatePlan, &'static str>`（新增）。

`Vm` 侧也分两张缓存：`fuse_cache` / `update_cache`（都是双向缓存，
"判否"也记住，判定不会每帧重算）。

### 2.3 执行：列内核 + 等价回退

`crates/rua-vm/src/column.rs`：

- **命中**（`column_update` 快路径）：按 `sym` 在 `desc.fields` 找列号，
  直接改那条 `Vec<Value>`，**不造对象、不开帧**。`Assign` 整列填同一个值；
  `Arith` 逐格算：整数走无分配 checked 快路，溢出 / 除零 / 浮点 / 字符串拼接
  交回 `Vm::arith`（和解释器执行 `Op::Add` 等是同一份代码，报错文案一致）。
  整条列用 `std::mem::take` 搬出来算完放回，出错也放回 —— 列不会被留空。
  命中后 `fused_runs += 1`。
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
  `可融合（仅 column.update 就地更新）：hp = hp - 捕获#0`，并在末尾多一行
  `列就地更新：N 个形状命中`；不归入"闭包融合"命中数。

## 3. 基准（release，20 万行，`bench_fusion column_update`）

| 路径 | 每行 | 相对 |
| :-- | --: | --: |
| `c.update(\|p\| { p.hp = p.hp - d })`（列内核） | **~6.8–7.5 ns** | 1× |
| 同句所在行式数组 `ps.for_each(\|p\| { p.hp = p.hp - d })`（共享对象、逐元素解释） | ~112–127 ns | ~16× |
| `c.update(\|p\| { if p.hp > 0 { p.hp = p.hp - d; } })`（回退：逐行拼对象 + 写回） | ~340–350 ns | ~48× |

同一轮里 `c.map(|p| p.hp)` 的基线是 3.8–5.3 ns/行，可见 `update` 的算术内核
比纯读列只多一层 checked 算术和逐格回写，量级合理。机器负载漂移明显，
只看量级与组内相对差。

## 4. 边界 / 未做

- 认不出 → 回退逐行（分支、局部变量、方法调用、链式访问、跨字段赋值
  `p.hp = p.mp`、右侧是字段的算术、多字段写入都回退）。回退是 O(行) 次对象
  分配 + 解释，慢但语义等价。
- 一次 `update` 只写一个字段；多字段需要多次 `update`（或自己写循环）。
- `for_each` 仍然给行拷贝、写不回列（与 `c[i]` 一致）；要写列用 `update`
  或 `c[i] = p`。
- 快路径报错位置指向 `c.update(...)` 调用行，回退报错指向闭包内指令行；
  错误种类与文案一致。
- 编译器、AOT 代码生成均未改动。

## 5. 测试

`crates/rua/tests/column_update.rs`（15 条）：常量/捕获赋值、捕获减血、
复合赋值 `-=`、乘法且不动其他字段、连续多次更新叠加、分支回退写回、
跨字段赋值回退、回退仍拿到捕获、空列无操作、溢出报错、除零报错、
字符串拼接（走 `arith`）、非函数实参分析期报错、参数个数报错。