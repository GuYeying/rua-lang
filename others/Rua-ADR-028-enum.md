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
| 2 | 载荷变体：Tuple / Struct 的构造与字段布局 | ✅ 完成 |
| 3 | 变体模式：`match s { Suit::Hearts => }` | ✅ 完成 |
| 4 | 穷尽检查：变体集合封闭，不需要 `_` | ✅ 完成 |
| 5 | `Result` 迁移：`Ok` / `Err` 从 `Builtin` 降成标准库 enum | ✅ 完成 |

第 5 步依赖 `.rua` 标准库源码注入机制，那是独立工程。

## 3. 第 1 步的实现要点

- `EnumInfo.variants: Vec<VariantInfo>`，`VariantInfo { name, tag, shape, span }`，`VariantShape` 分 `Unit` / `Tuple(Vec<TypeRef>)` / `Struct(Vec<(String, TypeRef)>)` —— 载荷保留完整 `TypeRef`（容器实参、`?`、`dyn` 都在里面），构造点才能做真正的类型检查。
- 分析层：`Suit::Hearts` 的静态类型推导为 `Ty::Named(<enum 全名>)`。
- 建表：enum 与 struct 共用同一个 `pending` 队列；descriptor 的字段区只有 `$tag`（`Kind::Int`，offset 0）。
- emit：`NewObject` + `InitField($tag)`，零新操作码。构造用的临时槽在返回前 `free_to(mark)` 还掉 —— 调用窗口依赖 `next == dst + 1`，多占一个槽会让后续实参错位（踩过一次，`reflect::get(Suit::Hearts, "$tag")` 直接触发断言）。
- 三条诊断：变体名写错（列出全部变体）、载荷变体（明确"还没实现"，不能静默拼出只有 `$tag` 的对象）、单元变体后加括号（"不是函数"）。

## 3b. 第 2 步的实现要点

**字段布局**：`$tag` + 所有变体载荷的并集，**按字段名去重**。`Move(int, int)` 的载荷叫 `$0` / `$1`，`Point { x, y }` 的叫 `x` / `y`。同名共享槽（同一时刻只有一个变体活跃），不做按"最大变体"裁剪的真 union —— descriptor 描述的是整个类型，字段名必须能被 `GetFieldDyn` 找到，而同一 offset 属于哪个变体在 descriptor 里表达不了。代价是空间等于各变体载荷之和，换的是零歧义。

**载荷字段的 `Kind` 一律 `Object`**：同名不同型（`A { x: int }` / `B { x: string }`）只能退成 Object；GC 按 `ref_slots` 扫，不看这个字段，宽松一点不会漏扫。

**`layout_hash`** 现在算：`$tag` + 每个变体的 `($名字, #载荷个数)` + 每个载荷字段的 `(字段名, 类型名)`。增删变体、重排、改载荷个数或类型都等于改 ABI。

**字段读取的静态类型**：`p.x` 一律 `Ty::Dynamic`。因为 `p` 可能是别的变体，那个槽还是空的；若静态给 `int`，`p.x * 10` 会在 `p` 是 `Quit` 时按整数快路径崩，把"用户忘了判 tag"藏进运行期。这是半强类型"标了才管"的直接推论，也是 ADR-024 的延伸。

**构造的两条入口**：元组变体走 `Call`（`Msg::Move(1, 2)`，AST 上是"调用"），结构变体走 `StructLit`（`Msg::Point { x: 7 }`）。两条都要在"当成未知函数 / 未知类型"之前拦 —— 否则用户写对了名字却收到「未知函数 `Msg::Move`」。

**四条新诊断**：载荷个数不符、载荷类型不符、结构变体缺字段 / 多字段、括号用错（元组用 `{}` 或结构用 `()`）。

## 3c. 第 3 步的实现要点

**AST**：`PatternKind::Variant { path, items }`（元组变体专用），结构变体复用已有的 `PatternKind::Struct { path, fields, rest }` —— 同一个节点按 `path` 解析成 struct 还是 enum 变体。这样 `Msg::Point { x, y }` 不必新增节点，struct 的 `..` 语法也免费继承。

**语法**：标识符后面跟 `(` 时，若「路径多段」或「首字母大写」就当变体模式解析；单段小写 `f(x)` 报「模式里不能写函数调用」，防止把谓词误当解构。

**踩到的 parser bug**：模式路径的循环只吃 `.`、不吃 `::`，`Msg::Quit` 只解析出 `Msg` 就停在 `::` 上，报「match 分支需要 `=>`」。修好后同一处一并支持两种分隔符。

**静态类型收窄**：`Msg::Quit` 这类模式会把 scrutinee 的静态类型 `narrow` 到 enum 全名；载荷子模式按 `VariantShape` 里记的 `TypeRef` 逐个 `resolve`，所以 `Msg::Move(a, b)` 里的 `a`、`b` 就是 `int`，`a + b` 不用 `as`。这是第 2 步保留完整 `TypeRef` 换来的收益 —— 只存类型名的话，`Move(array<int>)` 这种载荷就绑不出正确的容器类型。

**emit 的两块积木**：`enum_tag_miss`（`IsType` 比类型 + `GetFieldDyn("$tag")` + 比编号，**两步都必要**：`IsType` 挡掉"根本不是这个 enum"的值，tag 挡掉别的变体）和 `field_of`（把载荷读进新槽）。元组分支再按 `$i` 取值，结构分支按字段名取，两者之后都递归 `pat_test` 处理子模式。

**诊断**：变体名拼错（列出全部变体）、载荷个数不符、把元组变体写成 `{}` 或反过来、以及把类型名当模式写时明确指路「类型模式直接写 `X`，能力模式写 `dyn Trait`，变体写 `枚举::变体`」。

**顺带修的 parser bug**：`if f(Point { x: 1 }) == p {` 解析不了 —— `if` 条件里置的 `no_struct` 没有在调用参数的 `(` 里解除，`{` 被当成块的开始。`parse_args` 现在和 `parse_paren` 一样存/清/恢复该标志。变体模式测试撞上它才暴露。

## 3d. 第 4 步的实现要点

**触发条件收得很窄**：只有 `scrutinee` 的静态类型是 `Ty::Named(n)`、`n` 能查到 `EnumInfo`、**且 `nullable == false`** 时才走 enum 穷尽。`Msg?` 被排除是有意的 —— 它多出一个 `None`，那是变体表之外的值，闭集假设不成立。`any` 更不用说，静态根本不知道里头是什么，两条都退回「必须写 `_`」的旧规则。

**保守的覆盖判定**：一个变体分支只有在其载荷**全是 `is_catch_all`** 时才算覆盖整个变体。`Msg::Move(0, b)` 盖不住 `Move(1, 2)`，所以它既不凑穷尽，也不构成重复。这样规则只有一句「盖住整个变体才算」，不需要区间分析，也不会因为子模式而误判。

**或模式**：`M::A | M::B` 里的每个变体各自计入覆盖；其中一个全覆盖（`_ | x`）就整体算全覆盖。带绑定的或模式仍被 emit 拒绝（第 3 步的规则），只是这条拒绝的依据原先漏了变体模式 —— `pat_has_binding` 没有 `PatternKind::Variant` 分支，`A(x) | B(x)` 能过检查然后在运行期读到未初始化的槽（两个分支的 `x` 绑到不同槽，body 读的是后一个）。补上这个分支后直接报错，不再有静默 None。

**重复分支**：只在「两个分支都完整覆盖同一变体」时报「前面已经完整匹配过，这个分支不会命中」。这是不可达检查里唯一确定能做的一类 —— 类型模式与能力模式的重叠（`Sq` vs `dyn Shape`）还留着，那需要特异性排序，是另一批工作。

**emit 侧没改**：`match_expr` 本来就在「没有兜底分支」时补一条 `LoadNone`。穷尽检查保证这条不可达，所以不需要生成"最后分支兜底"的特化代码 —— 少一处优化，少一处不一致。

## 3e. 第 5 步 5a：标准库注入链路

**这不是新机制，是把已有的模块加载用起来。** `ModuleLoader::load(path) -> ModuleSource` 早就是唯一的 IO 抽象，`MemoryLoader` 就是「名字 → 源码」。标准库只是把源码从磁盘搬到 `.rodata` —— `Revision` 按内容哈希，缓存天然正确，不需要额外的失效逻辑。

### 三个真的挡路的东西

**1. `std.*` 被短路。** `graph.rs` 的 `is_builtin_namespace` 认所有 `std.*`，三处调用全跳过加载，所以 `use std::result;` 今天什么都不做。修法是把它拆成两个概念：

- `is_builtin_namespace(logical)`：**只认两层**（`std`、`std.reflect`）。原因很具体 —— `use_module` 取最长前缀时，`use std::result::Result;` 的 `std.result.Result` 三段也会被 `starts_with("std.")` 命中，于是返回它、`std.result` 永远加载不上。这就是「未知函数 `Result::Ok`」的真正原因。
- `Loader::is_loaderless_builtin(logical) = is_builtin_namespace(logical) && !self.loader.exists(logical)`：有源码的 `std.result` 正常加载，无源码的 `std.reflect` 仍跳过、符号从 `ExternalSymbols` 来。`visit` 的 deps 收集与 `analyze_all` 的 deps filter 都改用它。

**2. 变体路径只认两段。** `m::E::A` 报「未知的名字」，标准库的 enum 跨模块引用会立刻撞上。分析层加 `variant_path(path) -> Option<(String, &str)>`（末段是变体，前面 `join("::")` 当 enum 名），emit 加同构的 `split_variant(&[String])`。

这里踩过一个坑：一开始用 `.` 连接，而 `short_name` 只按 `::` 切，`m::E::B(2)` 报「未知函数」。改回 `::` 后正常 —— 所有 enum 名拼接必须用 `::`。

穷尽检查的 `variant_tag` 也从「只认两段」放宽到「末段是变体名、段数不限」，否则 `m::E::A` 在 `match` 里不算覆盖，穷尽检查会误报「还有变体 A、B 没有分支」。

**3. 跨模块的变体表不存在。** `ExternalSymbols` 只有 `traits/structs/fns/fields/methods`，跨模块的 `Result::Ok(x)` 只是「未知的名字」。改动：`ExternalSymbols` 加 `pub enums: HashMap<String, EnumInfo>`（限定名与裸名各一份键），`export_into` 与 `merge` 各加一行；`EnumInfo` 加 `Clone`；emit 侧的 `Types` 加 `enum_infos` + `enum_variant_info`。

`Infer::enum_variant` 返回 **owned** 的 `(String, VariantInfo)`：外部表的键和变体分属两张 map，借出来绕不开生命周期。查名字的顺序是「本模块全名 → 本模块裸名 → 外部全名 → 外部裸名 → 末段唯一匹配」，最后那一档是为了让 `result::Result::Ok`（模块别名 + enum + 变体）也能命中。

### 源码放哪、怎么进二进制

`crates/rua/src/std_lib.rs`：

```rust,ignore
const MODULES: &[(&str, &str)] = &[
    ("std.result", include_str!("../../../std/result.rua")),
];
```

路径相对 `crates/rua/src/`，上三级才是 workspace 根。`std/result.rua` 必须放在 `Rua/std/`（workspace 内，与 `examples/` 并列），放到仓库根的 `std/` 会 `include_str!` 找不到 —— 踩过一次。

`StdLoader { inner: Box<dyn ModuleLoader> }`：`load` 先查内嵌表再退 inner，`exists` 同理，`has_source` 静态方法供 graph 用。`rua-cli` 三处 `FsLoader::new(...)` 全部包成 `rua::StdLoader::new(Box::new(...))`。

### 过渡期的 `std/result.rua`

```rua
pub enum Result { Ok(any), Err(any) }
```

5a 阶段这只是表示，内建的 `Ok` / `Err` 还是 dict。5b 之后两套合并成这一套，见 3f。

## 3f. 第 5 步 5b：`Ok` / `Err` 改走 enum

### 一个类型只能有一份 descriptor

`Result` 有两条来源：`std.result` 模块里的声明，和给「没有模块图的单文件编译」兜底用的
`EnumInfo::builtin_result()`（`analyze_source` / `Compiler::compile` 走这条）。

**不能两边都注入**：`Types::build` 会为每个模块的 `Result` 各建一个 descriptor，
`Result::Ok(1)` 与 `Ok(1)` 拿到两个不同的 `type_id`，`match` 的 `IsType` 全部落空。

所以注入条件是「本模块没有 **且** 外部表也没有」。多模块路径下 `analyze_all` 先把
`std.result` 的符号 `export_into` 给每个模块，注入就被跳过，全程序只有一份。

### 裸名 `Ok` / `Err`

它们是 prelude 里的名字，不带 `use` 也要能写，所以不走模块路径解析。三处各认一次：

- 分析层 `Call`：单段 `Ok` / `Err` → `enum_variant("Result", name)`，返回 `Ty::Named`。
- 分析层 `variant_ref`：单段路径直接当作 `("Result", name)`（`variant_path` 仍要求 ≥2 段，
  `StructLit` 那条路不能放宽，否则 `Point { x }` 会被当成变体去找）。
- emit `enum_variant_of_path`：单段走 `Types::result_variant`。

`variant_tag`（穷尽检查用）从「只认两段」放宽到「只看末段、段数不限」：单段小写是
`Binding` 走不到那里，单段大写 `Point` 只有在它是某个 enum 的变体名时才命中，而那时
scrutinee 也是那个 enum。

`Builtin::OkVal` / `ErrVal` 删掉，后面的编号顺移（`ToIntVal` 6、`ToFloatVal` 7、
`Implements` 8）。`Call` 的 aux 是编译产物，不跨版本持久化，顺移没有兼容问题。

### `?` 读 `$tag`（**已被 ADR-029 撤掉**）

> 下面两节记录的是 5b 当时的做法：`?` 认 `Result` 的变体，`Ok` 取载荷、`Err` 整值上抛。
> **ADR-029 把这一层收掉了** —— `?` 只看返回类型是否可空，值是 `None` 就早退，其余
> 原样透传；`TryPropagate` 不再带 tag，`Result` 也不再参与。`Result` 回到普通类型，
> 错误传播靠 `match` + `return`。保留原文是为了说明"为什么当初会往这个方向走"。

`Op::TryPropagate` 的 `c` 当时带「成功变体的 tag」，由 emit 查 `Types::result_variant("Ok")` 填。
VM 只比数字，不假设 `Ok` 是第 0 个 —— 变体顺序是 ABI，以后改顺序不该让 `?` 静默反过来。

判「是不是 `Result`」用 `desc.name` 的末段（descriptor 名是 `std.result::Result`）。
不是就原样透传，和改之前一样宽容。

### `?` 的静态类型是载荷（**同样已撤**）

原来（5b 时）的 `Try` 直接返回内层的类型，于是 `let v = f()?; v + 1` 会把 `v` 当成 `Result`
去查运算符重载。当时改成：内层是 `Named(...Result)` 时返回 `Ok` 变体第一个载荷的类型
（`any` → `Dynamic`）；不是 `Result` 的（`T?` 可空值）保持内层类型。ADR-029 之后统一
回到「内层类型去掉 nullable」，没有这一支。

### 第一个 `impl Display`

```rua
impl Display for Result {
    fn fmt(self) -> string {
        match self {
            Ok(v) => "Ok(" + to_string(v) + ")",
            Err(e) => "Err(" + to_string(e) + ")",
        }
    }
}
```

不写它的话 `print(Ok(5))` 是 `<Result#3>`（默认渲染带对象槽号），教程里没法写例子。

顺带修了 `fmt_of_expr`：它原来只认 `static_ty_of` 的字面量 / 路径 / struct 字面量，
构造表达式（`Ok(1)`、`Msg::Move(..)`）与「返回 `Result` 的函数调用」都拿不到静态类型，
所以永远走默认渲染。现在 `Call` 分三种情况：enum 变体构造 → 查变体表；`Ok`/`Err` →
查 `Result`；普通函数 → 查签名返回类型。

### `Result` 对 `use` 是幂等的

注入的 `Result` 是语言级名字，不是本模块的声明。`use std::result::Result;` 再绑一次
应该允许（用户可能为了让来源显式而写），所以 `local_kind` 对「span 为空且名字是
`Result`」的那份返回 `None`，跳过冲突检查。

## 4. 验证

- `cargo test -q --workspace`：**366** 全过（第 1 步 341、第 2 步 345、第 3 步 350、第 4 步 357、5a 363、5b 366）。
- `examples/*.rua` 12 个全过；`doc/examples/all.rua` 末行 `6`。
- 手工：`Msg` 四个变体的 tag 是 `0/1/2/3`；`Move(3, 4)` 的 `$0=3`、`$1=4`；`Point { x: 7, y: 8 }` 的 `p.x=7`、`p.y=8`；字段区 `["$tag", "$0", "$1", "x", "y"]`。
- 诊断逐条验过：个数、类型、缺字段、多字段、括号用错、单元变体加括号、变体名拼错、模式里写变体却漏载荷、载荷个数对不上、漏变体（点名）、`Msg?` 仍需 `_`、`any` 仍需 `_`、重复变体、或模式带绑定。
- 变体模式实测：四种变体各自命中；`Move(a, b) => a + b` 得 7、`Point { x, y } => x * y` 得 30（不需要 `as`，证明载荷绑定的静态类型是对的）。
- 5a 实测：`use std::result::Result;` → `Result::Ok(42)` / `Result::Err("boom")` 构造正常，`reflect::name(type_of(..))` 得 `Result`，两个不写 `_` 的 `match` 分别得 `42` / `boom`；`mod m { pub enum E { A, B(int) } }` 里 `m::E::A` / `m::E::B(2)` 得 `<E#0>` / `<E#1>`；真跨模块（`a.rua` 定义 `pub enum R`、`b.rua` 用 `R::Ok(1)`）得 `<R#0>`。
- 5b 实测：`print(Ok(5))` 得 `Ok(5)`、`print(Err("x"))` 得 `Err(x)`；`reflect::name(reflect::type_of(Ok(1)))` 是 `Result`；`Ok(1)` 与 `Result::Ok(1)` 同类型、同 tag；`examples/try.rua` 输出 `Ok(42)` / `Err(必须为正数)` / `失败：必须为正数`；`doc/examples/all.rua` 输出 `Ok(5)` / `Ok(1)` / `Err(除以零)`、末行仍是 `6`。（当时那版还有「`?` 三层链取载荷/上抛」的实测，ADR-029 之后已不适用。）
- ADR-029 之后：**370** 全过；`?` 的用例改成可空语义（解包、上抛、三层、`Result` 不被解包、`-> Result` 里用 `?` 报错），`Result` 的传播改由 `match` 覆盖。
