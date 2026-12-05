# ADR-027：类型收口——`dyn` 标注、类型模式、`has`/`as` 对等

状态：已决策（2026-12-05），分步实施

关联：ADR-012（`as` 断言）、ADR-018（`has`）、ADR-025（`Option` 退役）、ADR-026（`?` 与类型参数）

---

## 1. 背景：三个洞都出自同一处

**洞一：trait 和 struct 在类型位置长得一样。**

```rua
fn a(s: Shape) -> int    // 这是"任何实现 Shape 的"？
fn b(s: Sq) -> int       // 这是"必须是 Sq"？
```

两者在 `Ty` 里都是 `Ty::Named(String)`，读者和编译器都无法一眼区分"接口约束"和"具体类型"。

**洞二：`has` 被当成 bool 用。**

实测 `if v has Shape { ... }`：

```
运行时错误：类型不匹配 (17:5): 分支条件必须是 bool（Rua 没有 truthiness）
```

而且路径更糟：`has` **先跑完断言**（成功才交原值），然后 `if` 才发现不是 `bool`。如果断言失败，得到的是 `has 断言失败` 的 panic，根本走不到 `else`。它既不是查询也不是分支。

**洞三：`any` 开锁有多条路。**

`as`、`has`（隐式收窄）、`reflect::implements`（字符串）、`reflect::type_of`（元数据）四条路混在一起，AOT 无法枚举转换点。

三个洞的共同解法是**收口**：类型位置只有一个写法，`any` 只有一个出口，函数只有一种语义。

---

## 2. 决定一：`dyn T` 是唯一能写 trait 的语法

| 写法 | 语义 | 状态 |
| --- | --- | --- |
| `Sq` | 具体类型 | 保留 |
| `dyn Shape` | 运行期按方法表分派 + 接口约束 | **新增，唯一写法** |
| `Shape`（裸写） | —— | **报错**：trait 当类型要写 `dyn Shape` |
| `impl Shape` | —— | **不引入** |

### 为什么不引入 `impl`

`impl Trait` 在 Rust 里是"编译期单态化、零虚调用"，与 Rua 的运行期分派**语义相反**。借同一个词装相反语义是最坏的选择。而且它只能出现在参数/返回位置，字段 `item: impl Shape`、`array<impl Shape>` 连 Rust 都不允许——同一个 trait 会出现三种写法。

静态化在 Rua 里是 **AOT 的自动优化**，不是语法标记。`dyn Shape` 恰好是给 AOT 的信息：允许按调用点特化。

### 改名记录：原本已有 `impl Shape`

实施时发现 `impl Shape` 作为类型前缀**早就实现了**（`parser.rs` 的 `parse_type` 吃 `impl`，`TypeRef.is_impl`，`call_sig` 里调 `impl_bound`）。它的实际语义恰好就是"编译期约束 + 运行期查表"，没有单态化。

本次改名的理由不是功能，是**措辞**：`impl` 在 Rust 里意味着单态化，会误导读者以为有静态分派。统一改成 `dyn`，全仓库 `is_impl` → `is_dyn`，`Keyword::Impl` 仍保留给 impl 块。

### 三个层级

```rua
fn a(x: any) -> int            // 完全动态
fn b(s: dyn Shape) -> int      // 动态分派 + 接口约束
fn c(s: Sq) -> int             // 具体类型
```

### 实现

- `Ty` 新增 `DynTrait(String)`（多 trait 时存 `Vec<String>`）；
- parser 在类型位置识别 `dyn` 前缀；
- `check_type_ref`：裸 trait 名 → 报错并提示；
- `display` 输出 `dyn Shape`；
- `impl_bound` 对 `DynTrait` 的成员逐个检查。

---

## 3. 决定二：类型模式进 `match`

```rua
match v {
    int => ...,            // 精确类型，分支内 v 收窄成 int
    float => ...,
    string => ...,
    Sq => ...,             // 精确的 struct 类型
    dyn Shape => ...,      // 实现了 Shape（任意 impl）
    dyn Shape + Named => ...,  // 多 trait
    _ => ...               // 必须有
}
```

### 语法冲突与解法

`int`/`float`/`string`/`bool`/`any`/`number` **不是关键字**（`Keyword` 枚举里没有），现在写在模式位置会被解析成 `Binding("int")`——静默绑定变量。

解法不加关键字：

| 名字 | 处理 |
| --- | --- |
| 内建类型名（小写集合） | parser 直接产 `PatternKind::Type`，不产 `Binding` |
| 大写名字 | AST 仍是 `Path`，**分析层**判定：已知 struct → 类型模式；已知 trait → 报"要写 `dyn`"；都不是 → 现有"Rua 没有枚举" |
| `None` | 已是 `Lit::None`，不动 |

代价：内建类型名不能当变量名。顺手加检查。

### 语义规则

1. **穷尽**：出现类型模式时必须有 `_`。类型空间开放（用户随时加 struct），不可能穷尽。
2. **顺序**：先写的赢。`Sq` 要写在 `dyn Shape` 前面，否则永远不可达（可警告，不强制）。
3. **收窄**：`int` 分支内 `v` 是 `int`；`dyn Shape` 分支内 `v` 是 `dyn Shape`。
4. **不支持** `number` 当模式（它是 `int | float` 的合称，写 `int | float` 即可）。
5. **不支持** `array<int>` 当模式（太细）。

### emit 必须是专门指令

类型模式编译成：

```
Op::IsType   dst, v, TypeId
Op::Implements dst, v, TraitId
```

**不许降糖成 `reflect::type_of` + 字符串比较**。AOT 需要字节码里的类型字面量做两层分派，降糖后它就看不见了。

---

## 4. 决定三：`has` 与 `as` 严格对等

两者是**同一个机制的两个入口**，都是 `match + panic` 的糖：

```rua
v as Point                    // match v { Point => v, _ => panic("期望 Point") }
v has Shape                   // match v { dyn Shape => v, _ => panic("期望 Shape") }
```

| 构造 | 判据 | 结果 | 失败 |
| --- | --- | --- | --- |
| `v as T` | `IsType` | 交原值，静态收窄成 `T` | `Panic` |
| `v has T` | `Implements` | 交原值，静态收窄成 `dyn T` | `Panic` |

区别只是"模式是具体类型还是 trait"，语义完全一致。

### 现在的实现已经对了

`ExprKind::Has` 的 emit 是 `Move 值 → Implements → JumpIf 成功 → Panic → Move dst, 原值`（`emit.rs:1307`），注释写明"和 `as` 一致：交出的是原值，不是 bool"。所以**行为不用改**，只做两件整理：

1. 文档写成糖，不再当独立机制；
2. 两条 emit 路径合并成一个函数，参数是"判据"（`IsType` / `Implements`）。

### `if` 里怎么办

`has` 不返回 `bool`，所以 `if v has Shape` 报"条件必须是 bool"。这不是缺陷。

替代是 **`match` 两分支**，不是 `reflect`：

```rua
match v {
    dyn Shape => { /* 是 */ },
    _ => { /* 不是 */ }
}
```

分支内还能收窄，比 `if reflect::implements(v, "Shape")` 更好（无字符串、拼错能报、分支内不是 `any`）。

---

## 5. 决定四：`reflect` 降级为元数据，删 `reflect::implements`

`reflect::type_of` 把类型变成**运行期数据**，整条静态优化链在第一步就断了：不能跳表、不能收窄、不能内联、不能拆箱。

它的合法用途只有"类型本身是要处理的数据"：日志、序列化、调试器、错误消息。

| 接口 | 处理 |
| --- | --- |
| `reflect::type_of(v)` | 保留，降级为元数据；只对对象有效（现状） |
| `reflect::name(t)` | 保留 |
| `reflect::implements(v, "T")` | **删除**，被 `match { dyn T => ... }` 取代 |

文档里明确写"分支不要用 `reflect`"。

---

## 6. 决定五：`Ty::Never`

### 问题

想让断言能抽象成函数：

```rua
fn expect_int(v: any) -> int {
    match v {
        int => v,
        _ => panic("期望 int")
    }
}
```

这个函数的返回类型会被推成 **`any`**。证据在 `common_ty`（`types.rs:842`）：`int` 与 `panic` 的返回类型不同 → 落到 `Some(Ty::Dynamic)`。

根因：`Ty` 没有 `Never`，`panic` 只能被当成返回 `any`。

### 决定

- `Ty` 新增 `Never`；
- `panic` 的内建签名返回 `Never`；
- `common_ty`：`Never` 与 `T` 合流取 `T`；
- `compatible` / `check_value`：`Never` 可赋给任何类型；
- `display` 输出 `never`。

这不是为断言函数专设的——`return`、`break`、`?` 的类型推导都需要它。

### 附带结论：没有泛型时断言函数是"每类型一个"

```rua
fn expect_int(v: any) -> int
fn expect_point(v: any) -> Point
fn expect_shape(v: any) -> dyn Shape
```

这是 `as` / `has` 保留为糖的主要理由：它们是不需要泛型就能通用的断言原语。

---

## 7. 决定六：AOT 的分派约定（现在就定，为将来留口）

### 两层分派

`Value` 的 tag 封闭（`None/Bool/Int/Float/Str/Array/Dict/Object/Future`），用户 struct 全在 `Object` 里：

```
第一层：按 Kind 跳表        ← 10 个出口，与分支数无关
第二层：仅 Object，按 TypeId / 方法表
```

### 增益来自分支体，不是分派

| 阶段 | 解释器 | AOT（无类型模式） | AOT（有类型模式） |
| --- | --- | --- | --- |
| 进入 match | 逐分支测 | 逐分支测 | 读 1 次 tag，跳表 |
| 分支内 `v * 2` | 读 tag + 拆箱 + 运算 | 读 tag + 拆箱（静态仍是 any） | 零读，`imul` |
| 出口 | 装箱 | 装箱 | 装箱（不逃逸可省） |

**`any` 的 tag 阅读消不掉，但可以从 N 次降到 1 次**；更大的差距在拆装箱从"每条指令"降到"每次跨边界"。

### 三条硬约定

1. 类型模式必须是 `Op::IsType` / `Op::Implements`，不许降糖成函数调用；
2. 分支体编译成**同一函数内的基本块**，不要函数化（否则内联边界被切断）；
3. 所有特化都基于"编译期已知信息"，不做运行期猜测，因此**没有 guard、没有 deopt**。

### 三层 `dyn` 优化（AOT）

| 层 | 判据 | 动作 |
| --- | --- | --- |
| 1 | 全程序 `impl T` 唯一 | `dyn T` 静态化为该具体类型 |
| 2 | 多个 impl，但调用点实参静态已知 | 该调用点直连 |
| 3 | 其余 | 保持 `dyn` |

前提：impl 集合编译期封闭（模块编译期内联、`.ruai` 编译期声明、宿主无注册入口）。**将来若开放宿主动态注册 impl，第 1、2 层必须禁用或加 guard**——记为风险。

---

## 8. 决定七：标准库 trait 收敛

### 保留 / 砍掉 / 补充

| 类别 | 保留 | 砍 | 补 |
| --- | --- | --- | --- |
| 结构 | `Default`、`Clone` | | |
| 相等/序 | `Eq`、`Ord`、`Hash` | `PartialEq`、`PartialOrd` | |
| 显示 | `Display`、`Debug` | | |
| 运算 | | | `Add`/`Sub`/`Mul`/`Div`/`Rem`、`Neg` |
| 遍历 | | | `Iter`/`Step` |

### 为什么砍 `Partial*`

Rust 里 `Eq` 的全部内容是一行 `pub trait Eq: PartialEq<Self> {}`——空 trait + supertrait，靠泛型 bound `K: Eq` 消费。Rua 三样都没有（无 supertrait、无空 trait、无 bound），`Eq` 只能退化成 `PartialEq` 的完整复制：

```rua
trait PartialEq { fn eq(self, other: any) -> bool; fn ne(self, other: any) -> bool }
trait Eq        { fn eq(self, other: any) -> bool; fn ne(self, other: any) -> bool }   // 抄
```

四个 trait、`eq` 声明四遍、用户写四个 impl，运行期行为完全相同。

而 `Partial*` 存在的唯一理由是 NaN 破坏自反性——这个危险在 Rua 里已经由 dict 拦住（键只允许 `None/bool/int/string`，实测报错），float 进不了哈希容器。

### NaN 规则（写进文档）

| 表达式 | 结果 |
| --- | --- |
| `nan == nan` | `false`（IEEE 754，与 Python/JS 一致） |
| `nan < x` / `nan > x` / `nan <= x` / `nan >= x` | 全 `false` |
| 排序 | NaN 排最后，用 `float::total_cmp` 内建 |

### `Eq` / `Ord` 的形状

```rua
trait Eq  { fn eq(self, other: any) -> bool }
trait Ord { fn cmp(self, other: any) -> int }    // -1 / 0 / 1，永远有结果
```

### 约束：`Eq` 与 `Hash` 绑定

- 实现 `Eq` 未实现 `Hash` → 当 dict 键时运行期报错；
- 实现 `Hash` 未实现 `Eq` → 编译期报错。

`Hash` 延后到 `derive` 一起上线——手写 `Hash` 出错是"存进去取不出来"，静默且极难查。

### `derive` 延后到宏系统

过渡期手写 impl 必须**纯结构化**（逐字段），否则将来 derive 展开行为变化。给自定义语义另起名字，不占用 `Eq`/`Clone`。

---

## 9. 实施计划

| 步 | 内容 | 依赖 | 状态 |
| --- | --- | --- | --- |
| 1 | `Ty::Never` + `panic` 返回它 + 合流/兼容规则 | — | **已完成**（`20f986e`） |
| 2 | `dyn` 标注（类型位置）：`impl` → `dyn`，裸 trait 名报错 | — | **已完成** |
| 3 | 类型模式 → `IsType` / `Implements` | 2 | **已完成** |
| 4 | `has` / `as` 合并 emit，文档改写成糖 | 3 | **已完成** |
| 5 | 删 `reflect::implements`，文档改指 `match` | 3 | **已完成** |
| 6 | 修洞：容器元素查 trait、`impl for int` 拒绝、inherent/trait 同名冲突 | 2 | **已完成**（`af4edd3`） |
| 7 | `Eq` / `Ord` → 算术运算符 → `Iter` → `Display`/`Debug` | 2 | **进行中**（`Eq`/`Ord`、`for` 迭代器协议已完成；剩 `Display`/`Debug`） |
| 8 | 宏 → `derive` → `Clone`/`Default`/`Hash` | — | 待做 |

第 1 步独立、无破坏性，先做。

---

## 10. 已实测的现状（作为基线）

| 项 | 结果 |
| --- | --- |
| `fn show(s: Shape)` 传 `Sq` | 通过，输出 9 |
| 传未实现 trait 的类型 | 编译期报"没有实现 trait" |
| `struct Holder { item: Shape }` | 通过 |
| `array<Shape>` 放未实现类型 | **静默通过（洞）** |
| impl 返回类型不符 | 编译期报错 |
| impl 缺方法 | 编译期报错 |
| 重复 impl | 编译期报错 |
| `impl Showable for int` + `has` | 语法通过，运行期断言失败（洞） |
| inherent 与 trait 同名方法 | trait 版静默胜出（洞） |
| `if v has Shape` | 运行期"条件必须是 bool" |
| `trait Shape: Named` | 语法不支持 |
| trait 默认方法 | 明确不支持 |
| `s.nope()` | 报"返回值类型未知"，诊断错位 |

---

## 11. 改动位置（第 1 步）

| 文件 | 内容 |
| --- | --- |
| `rua-analysis/src/types.rs` | `Ty::Never` 变体；`display`、`compatible`、`is_numeric` 等 match 补分支；`common_ty` 合流规则 |
| `rua-analysis/src/lib.rs` | `panic` 内建签名返回 `Never`；`check_value` 放行 `Never` |
| `rua-analysis/tests/types.rs` | 新增：`panic` 分支不污染 `match` 类型 |
