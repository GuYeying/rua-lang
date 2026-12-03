# Rua ADR-005：指令集、常量池与反汇编

> 状态：**已定**（2026-12-03）。可直接据此实现 `rua-compile` 的 codegen 与 `rua-vm` 的分派循环。
> 前置：ADR-002（Value / 描述表 / GC）、ADR-004（编码 8 字节、调用约定、静态分析边界）。

---

## 1. 编码约定

```
byte 0: op        (u8)
byte 1: a         (u8)   // 通用槽号 / 目标
byte 2: b         (u8)   // 通用槽号 / 源
byte 3: c         (u8)   // 通用槽号 / 第三源；无意义时写 0
byte 4..8: aux    (u32)  // 常量索引 / 跳转偏移 / 符号 id，按 op 解释
```

* 帧内寄存器编号 `0..=255`，所以槽号一律 u8。**单函数槽数上限 255**（超过报编译错误，不做 spill）。
* 所有多字节字段小端。
* 未使用的操作数一律写 `0`，不许留脏值——反汇编和 diff 依赖这点的确定性。

### 1.1 opcode 分区

| 区间 | 用途 |
| --- | --- |
| `0x00` | `Nop` |
| `0x01–0x0F` | 常量与移动 |
| `0x10–0x1F` | 算术 / 位运算 |
| `0x20–0x2F` | 比较 / 逻辑 |
| `0x30–0x3F` | 类型检查与转换 |
| `0x40–0x4F` | 控制流 |
| `0x50–0x5F` | 函数与调用 |
| `0x60–0x6F` | 对象与字段 |
| `0x70–0x7F` | 数组与字典 |
| `0x80–0x8F` | 模块与全局 |
| `0x90–0x9F` | 杂项 |
| `0xA0–0xFF` | 预留（JIT / 扩展），v1 不占用 |

分区的目的不是省 opcode，是让 `match` 生成的跳转表里"相近功能的指令落在相近地址"，对解释器的分支预测更友好。

---

## 2. 常量池与字符串池

两张表，**都不参与 GC**：

```rust
pub struct ConstantPool {
    pub strings: Vec<Box<str>>,   // interned，按内容去重
    pub consts: Vec<Const>,       // 按位模式去重
}

pub enum Const {
    None,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(u32),        // 索引到 strings
    Func(u32),       // 索引到函数表（顶层 fn / use 进来的函数）
    Type(u32),       // type_id，供 reflect 与 CheckType 用
}
```

* **常量池里不许出现堆对象**（Array / Dict / Object / Number）。理由：常量池是编译产物的一部分、生命周期长于任何 `Vm`，放堆对象就要跨 VM 追踪引用计数，得不偿失。
* 字符串走独立池并 intern：`"hp"` 这种字段名在字节码里出现几百次，去重后 `SetFieldDyn` 的 `aux` 只是索引。
* 去重规则：`Int` / `Bool` / `None` / `Type` 按值；`Float` 按 `to_bits()`（`0.0` 和 `-0.0` 视为不同，因为 `Div` 的行为不同）；`Str` 按内容。

---

## 3. 指令表

约定：`a` 恒为写入目标（除标注为 "-"），`b`/`c` 为源或附加槽，`aux` 按列说明。所有数值槽都是"帧内寄存器编号"。

### 3.1 常量与移动

| op | 名称 | a | b | c | aux | 语义 |
| --- | --- | --- | --- | --- | --- | --- |
| `0x01` | `LoadConst` | dst | - | - | 常量索引 | `r[a] = consts[aux]` |
| `0x02` | `Move` | dst | src | - | - | `r[a] = r[b]`（含 `GcRef` 计数迁移） |
| `0x03` | `LoadNone` | dst | - | - | - | `r[a] = None` |
| `0x04` | `LoadBool` | dst | imm | - | - | `r[a] = Bool(b != 0)`（省常量池往返） |

不做 `LoadSmallInt`：ADR-004 决策 1 否决了位宽细分，小整数也走常量池，一条路径。

### 3.2 算术与位运算

| op | 名称 | a | b | c | aux | 语义 |
| --- | --- | --- | --- | --- | --- | --- |
| `0x10` | `Add` | dst | lhs | rhs | - | 见 §4.1 分派 |
| `0x11` | `Sub` | dst | lhs | rhs | - | |
| `0x12` | `Mul` | dst | lhs | rhs | - | |
| `0x13` | `Div` | dst | lhs | rhs | - | int 截断除；div by 0 → 运行时错误 |
| `0x14` | `Rem` | dst | lhs | rhs | - | 符号跟被除数（Rust `%`） |
| `0x15` | `Neg` | dst | src | - | - | |
| `0x16` | `BitAnd` | dst | lhs | rhs | - | 仅 int |
| `0x17` | `BitOr` | dst | lhs | rhs | - | |
| `0x18` | `BitXor` | dst | lhs | rhs | - | |
| `0x19` | `Shl` | dst | lhs | rhs | - | 移位量 ≥ 64 时为 0（Rust 语义，不 panic） |
| `0x1A` | `Shr` | dst | lhs | rhs | - | 算术右移 |

### 3.3 比较与逻辑

| op | 名称 | a | b | c | aux | 语义 |
| --- | --- | --- | --- | --- | --- | --- |
| `0x20` | `Eq` | dst | lhs | rhs | - | 结果 `Bool`；跨类型 `int`/`float` 先提升 |
| `0x21` | `Ne` | dst | lhs | rhs | - | |
| `0x22` | `Lt` | dst | lhs | rhs | - | 无 `<` 的类型（如 object）→ 运行时错误 |
| `0x23` | `Le` | dst | lhs | rhs | - | |
| `0x24` | `Gt` | dst | lhs | rhs | - | |
| `0x25` | `Ge` | dst | lhs | rhs | - | |
| `0x26` | `Not` | dst | src | - | - | 仅 `bool` |

* `&&` / `||` **不是指令**，由控制流实现（短路必须保留副作用顺序）。
* `==` 对 object/array/dict 比的是引用（`GcRef` 相等），不是结构相等。结构相等由 `reflect` 提供。

### 3.4 类型检查与转换

| op | 名称 | a | b | c | aux | 语义 |
| --- | --- | --- | --- | --- | --- | --- |
| `0x30` | `CheckType` | src | - | - | type_id | 不匹配 → `TypeMismatch`，带 span；匹配则**无写入** |
| `0x31` | `CheckNotNone` | src | - | - | - | `None` → `NullAccess` |
| `0x32` | `ToInt` | dst | src | - | - | `int`→原值；`float`→截断；`number`→拆箱；`string`→解析；失败报错 |
| `0x33` | `ToFloat` | dst | src | - | - | 同上，转 f64 |
| `0x34` | `ToString` | dst | src | - | - | 走 `Display`，无实现则 `<Type#slot>` |
| `0x35` | `TypeOf` | dst | src | - | - | 写入 `Value::Type(type_id)` |

* `CheckType` 是 ADR-004 §6.4 的入口检查，也是 §11 `type_meta.checked_at` 指向的指令。
* `ToInt` / `ToFloat` 是**显式**转换（脚本里写 `int(x)` 才生成），不做隐式插入。

### 3.5 控制流

| op | 名称 | a | b | c | aux | 语义 |
| --- | --- | --- | --- | --- | --- | --- |
| `0x40` | `Jump` | - | - | - | rel | `ip += aux`（相对当前 ip，单位=指令条数，有符号） |
| `0x41` | `JumpIf` | cond | - | - | rel | `r[a]` 为真则跳 |
| `0x42` | `JumpIfNot` | cond | - | - | rel | |
| `0x43` | `Return` | src | - | - | - | 见 ADR-004 §6.3 |
| `0x44` | `ReturnNone` | - | - | - | - | 等价 `LoadNone r0; Return r0`，省一条 |

* `JumpIf` 的"真"判定：只接受 `bool`；`None` / 其他类型 → `TypeMismatch`。不做 Python 式 truthiness。这条要写进语言文档，否则 `if some_object` 的语义会变成玄学。
* 跳转偏移有符号 32 位，理论上限 ±2G 条指令，实际无约束意义。

### 3.6 函数与调用

| op | 名称 | a | b | c | aux | 语义 |
| --- | --- | --- | --- | --- | --- | --- |
| `0x50` | `Call` | dst | argc | flags | 函数索引 | 调用常量池里的函数；见 ADR-004 §6.2 |
| `0x51` | `CallDyn` | dst | argc | 函数槽 | - | 调用 `r[c]` 里的函数值 |
| `0x52` | `Closure` | - | - | - | - | **保留**，v1 不实现（无捕获环境） |

`flags` 位定义：`bit0` = 参数已打包成 array（变参，v1 不置位），其余保留为 0。

### 3.7 对象与字段

| op | 名称 | a | b | c | aux | 语义 |
| --- | --- | --- | --- | --- | --- | --- |
| `0x60` | `NewObject` | dst | - | - | descriptor 索引 | 按 descriptor 分配，字段区清零为 `None` |
| `0x61` | `InitField` | obj | val | - | 字段槽号 | **仅用于字面量构造**，见 §4.2 |
| `0x62` | `GetFieldDyn` | dst | obj | - | 字段名（字符串池索引） | 运行时查 descriptor，未命中 → `FieldNotFound` |
| `0x63` | `SetFieldDyn` | obj | val | - | 字段名（字符串池索引） | 同上 |
| `0x64` | `CheckLayout` | obj | - | - | module_id | 热重载后校验 `layout_hash`，不符 → `StaleObject` |

* v1 **没有** `GetField`（静态偏移版）——这是 ADR-004 §9 的直接后果。字段访问恒走 `GetFieldDyn`。
* `CheckLayout` 只在"跨模块边界的字段访问"上插，由编译器决定；同模块内不插（模块已整体重载则对象已被替换）。

### 3.8 数组与字典

| op | 名称 | a | b | c | aux | 语义 |
| --- | --- | --- | --- | --- | --- | --- |
| `0x70` | `NewArray` | dst | cap | - | - | `cap` 是容量提示，0 表示默认 |
| `0x71` | `ArrayGet` | dst | arr | idx | - | 越界 → `IndexOutOfBounds` |
| `0x72` | `ArraySet` | arr | idx | val | - | |
| `0x73` | `ArrayPush` | arr | val | - | - | |
| `0x74` | `ArrayLen` | dst | arr | - | - | |
| `0x75` | `NewDict` | dst | cap | - | - | |
| `0x76` | `DictGet` | dst | dict | key | - | 缺键 → 返回 `None`（不报错） |
| `0x77` | `DictSet` | dict | key | val | - | |
| `0x78` | `DictLen` | dst | dict | - | - | |

只有这 9 条走专用指令，其余（`pop` / `insert` / `keys` / `join` …）都是 descriptor 上的方法调用。理由：这 9 条是循环体的常见形态，专用指令省一次 Call 帧；长尾方法用一次 Call 不值得为它加 opcode。

### 3.9 模块与全局

| op | 名称 | a | b | c | aux | 语义 |
| --- | --- | --- | --- | --- | --- | --- |
| `0x80` | `LoadModule` | dst | - | - | module_id | 取已注册模块的句柄（`use` 静态路径） |
| `0x81` | `LoadGlobal` | dst | - | - | 扁平全局索引 | ADR-004 决策 4C 的快路径 |
| `0x82` | `StoreGlobal` | src | - | - | 扁平全局索引 | |
| `0x83` | `LoadMember` | dst | module | - | 符号名 | 动态 `load` 的两级寻址慢路径 |

* `LoadGlobal` 的 `aux` 是编译期分配的全程序唯一索引，跨模块共享一张表。
* `LoadMember` 只用于动态 `module.load` 拿到的句柄，静态 `use` 一律编译成 `LoadGlobal`。

### 3.10 杂项

| op | 名称 | a | b | c | aux | 语义 |
| --- | --- | --- | --- | --- | --- | --- |
| `0x00` | `Nop` | - | - | - | - | 占位；也用于 patch 后填充 |
| `0x90` | `Panic` | msg | - | - | - | 抛 `UserError`，`r[msg]` 必须是 string |
| `0x91` | `GcCheck` | - | - | - | 计数器阈值 | 每 N 次循环插入一条，递减计数，归零触发 gen0 |

* `GcCheck` 由编译器插在**循环回边**上，不在每条指令里判断——否则解释器循环多一次分支。
* v1 不需要 `Breakpoint` / `Debug`，调试靠行号表 + 反汇编。

---

## 4. 三条关键语义约定

### 4.1 算术分派（不引入 typed opcode）

`Add` 一条指令吃 3×3 矩阵（`int` / `float` / `number`），按 ADR-002 §2.2 实现。`number` 分支拆箱后回到 `int` / `float` 的快路径。

**不做** `AddInt` / `AddFloat` 这类特化指令：ADR-001 已定"不做 typed opcode"，ADR-004 §9 又禁止"因为静态知道类型就选更快的指令"。性能靠 JIT。

### 4.2 字面量构造的例外：`InitField` 用槽号

`Circle { r: 1.0 }` 这种字面量，构造时字段用**编译期已知的槽号**直填，而不是 `SetFieldDyn` 的名字查找。

为什么这不算违反 §9：类型是**源码里写出来的**（`Circle` 就在那儿），不是推断出来的。这跟"标注"是同一类东西——声明，不是推导。同一个理由下，`InitField` 只允许出现在对象字面量的构造序列中，编译期强制：`NewObject` 与它的 `InitField` 必须在同一个基本块内相邻，中间不许有跳转或调用。

否则每次 new 一个 4 字段对象要做 4 次字符串查表，对象创建会比字段访问还贵。

### 4.3 短路与副作用顺序

`a && b`、`a || b` 必须编译成带 `JumpIf` 的分支，不能编译成 `And` 指令。理由：`b` 可能有副作用（函数调用），求值顺序是语义的一部分。

`if x { }` 的 `x` 只接受 `bool`，见 §3.5。

---

## 5. 反汇编输出格式

调试与测试的唯一真相来源，格式要稳定（golden test 直接比对文本）：

```
func main () -> None  slots=6  params=0
  0000  LoadConst      r0  #0            ; line 2
  0001  LoadConst      r1  #1            ; line 2
  0002  Add            r2  r0  r1        ; line 2
  0003  GetFieldDyn    r3  r1  "hp"      ; line 3
  0004  JumpIfNot      r3  +3            ; line 4
  ...
```

规则：

* 每行 `偏移(4 位十六进制) 助记符 操作数... ; line N`。
* 槽号写成 `rN`，常量写成 `#N`，字符串直接展开（因为池已 intern，展开不歧义）。
* 跳转目标同时给相对值和绝对偏移：`+3 (0006)`。
* `; line N` 在行号变化时才打印，连续同行的指令留空——省得每行都重复。

---

## 6. 每条指令的 profile 槽语义（ADR-004 §10.1）

profile 是**按 ip 索引的旁表**，不是每条指令都有意义。规则：

| 指令类别 | profile 记录什么 |
| --- | --- |
| 算术 / 比较 | 左右操作数的 kind 组合（最常见的两组） |
| `Call` / `CallDyn` | 实际目标函数 id（决定能不能 devirtualize） |
| `GetFieldDyn` / `SetFieldDyn` | 命中字段的槽号（决定能不能转成固定偏移） |
| `ArrayGet` / `DictGet` | 元素 kind |
| 其余 | 不记录，槽位留空 |

这是 JIT 最值钱的四个信息源：**类型、目标、字段槽、元素类型**。

---

## 7. 尚未覆盖，留给后续 ADR

1. `for x in it` 的降糖形态（用 `Iterator::next` 调用还是 `IterNext` 指令）
2. `match` 的编译形态（决策树 vs 跳转表）
3. 字符串插值 `"a{ x }b"` 的降糖
4. 异常（v1 无 `try/catch`，`Panic` 直接冒泡）
5. 字节码序列化格式（给缓存与 AOT）

---

> 本文与 ADR-002 / ADR-004 无冲突；`InitField` 的例外已在 §4.2 单独论证。
