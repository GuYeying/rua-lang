# ADR-028 enum 语义：从"零"到"单元变体"

- 状态：已采纳（分步实施，第 1 步完成）
- 日期：2026-12-05
- 影响面：`rua-analysis`、`rua-compile`、`rua-core`、文档

## 1. 背景

enum 的**语法层一直是完整的**：`parse_enum` 从 M1 就支持单元变体、元组变体、结构变体三种写法。但语义层是零：

- `EnumInfo.variants` 是 `Vec<String>`，载荷类型被丢弃；
- `Suit::Hearts` 构造不出来（emit 找不到函数，报"未知的名字"）；
- `match s { Suit::Hearts => }` 报"Rua 没有枚举"；
- `enum` 名能当类型标注，但造不出任何值。

它唯一的实际作用是参与"struct / enum / trait / 类型别名"四类互斥的重名检查。

`doc/05-能力边界.md` 原来把 enum 列在「决定不做」里（用 `struct` + `trait` 代替）。这个决定现在被推翻，理由有三条：

1. **`Result` 要从字典变成 enum**。现在 `Ok` / `Err` 是 Rust 硬编码的 `Builtin`，`?` 靠 `ok` 键的形状识别 —— 业务字典撞上 `#{ok: true, value: ...}` 会被静默解包，这是真实缺陷。
2. **穷尽检查只有 enum 能做**。struct 的字段集合、trait 的能力集合、类型模式的类型空间都是开放的；只有 enum 的变体集合在编译期封闭，`match` 才有可能不写 `_`。
3. **AOT 需要一个 tag 明确的值**。靠字典形状识别时，AOT 想拆箱得先证明"这不是业务字典"，证明不了就只能退回动态。

## 2. 决策

### 2.1 表示：Object + `$tag`（方案 A）

```text
Suit::Hearts  →  Object { desc: Suit, "$tag": 0 }
Suit::Spades  →  Object { desc: Suit, "$tag": 1 }
```

- 零新 `Value` 变体：VM 主循环每个 `match v` 不加分支。
- descriptor 免费：`type_id` / 字段 / 方法表 / `Display` / `reflect` 全部复用。
- `as` / `IsType` 天然可用。
- 与 struct 同构，只有一处差别：**字段集合由变体决定**。

开销是每个值一次堆分配，和 struct 一样。

**拒绝** `Value::Enum`：唯一优势是读 tag 少一次 `GetFieldDyn` 符号查找；代价是 VM 主循环、GC、`render`、`reflect`、`as` 全部要分叉，AOT 还要单独一套拆箱。表示是可替换的（enum 值只在构造点和读点产生与消费），有数据再换。

**拒绝** 编译成 int 常量：快，但丢掉 `type_id`，`type_of` / `as` / 方法分派全部失效。

### 2.2 tag 按声明顺序编号，且进 `layout_hash`

`Hearts` 是 0、`Spades` 是 1，**声明顺序即 ABI**。重排变体等于让旧值被解读成另一个变体，所以变体名与顺序都算进 `layout_hash`，跨版本缓存整体失效。

### 2.3 变体表独立于类型表

`Suit::Hearts` 是**值**不是类型。它不进 `Types.index` —— 进了就等于让 `by_name("Suit::Hearts")` 命中一个"类型"，`as Suit::Hearts` / `let x: Suit::Hearts` 都会被误放行。

单独一张 `enum_variant: HashMap<(enum 名, 变体名), (类型下标, tag)>`，enum 名同时登记全名与末段。

### 2.4 `TypeKind` 加 `Enum`

值表示和 struct 一样，但**语义不同**：struct 的字段集合开放，enum 的字段集合由变体表封闭。让 `reflect`、穷尽检查、将来的 AOT 拆箱能一眼分辨。

### 2.5 分步实施

| 步 | 内容 | 状态 |
| --- | --- | --- |
| 1 | 单元变体：构造 + 存储 + `type_of` + `as` | ✅ 完成 |
| 2 | 载荷变体：Tuple / Struct 的构造与字段布局 | 未开始 |
| 3 | 变体模式：`match s { Suit::Hearts => }` | 未开始 |
| 4 | 穷尽检查：变体集合封闭，不需要 `_` | 未开始 |
| 5 | `Result` 迁移：`Ok` / `Err` 从 `Builtin` 降成标准库 enum | 未开始 |

第 5 步依赖 `.rua` 标准库源码注入机制，那是独立工程。

## 3. 第 1 步的实现要点

- `EnumInfo.variants: Vec<VariantInfo>`，`VariantInfo { name, tag, shape, span }`，`VariantShape` 分 `Unit` / `Tuple(Vec<String>)` / `Struct(Vec<(String, String)>)`。载荷只留类型**名字**，`?` / `dyn` 修饰等第 2 步再细化。
- 分析层：`Suit::Hearts` 的静态类型推导为 `Ty::Named(<enum 全名>)`。
- 建表：enum 与 struct 共用同一个 `pending` 队列；descriptor 的字段区只有 `$tag`（`Kind::Int`，offset 0）。
- emit：`NewObject` + `InitField($tag)`，零新操作码。构造用的临时槽在返回前 `free_to(mark)` 还掉 —— 调用窗口依赖 `next == dst + 1`，多占一个槽会让后续实参错位（踩过一次，`reflect::get(Suit::Hearts, "$tag")` 直接触发断言）。
- 三条诊断：变体名写错（列出全部变体）、载荷变体（明确"还没实现"，不能静默拼出只有 `$tag` 的对象）、单元变体后加括号（"不是函数"）。

## 4. 验证

- `cargo test -q --workspace`：**341** 全过（原 334 + 7 个新 enum 测试）。
- `examples/*.rua` 12 个全过（新增 `enum.rua`）；`doc/examples/all.rua` 末行 `6`。
- 手工：tag `0/1/2` 正确；`reflect::name(type_of(...))` 返回 `Suit`；`as Suit` 恒真；字段区只有 `$tag`。
