# Rua 语言完整设计文档

> 版本 **0.1**｜日期 2026-12-03｜状态 **设计冻结**（除第 14 节列出的未定项）
> 本文是唯一权威规格，汇总并取代 ADR-001 ~ ADR-005。历史推导过程留在各 ADR 里，冲突以本文为准。
> 实现状态：未开始（空 crate）。

---

## 1. 定位

### 1.1 是什么

Rua 是一门**面向 Rust 生态的嵌入式脚本语言**。语法以 Rune 为蓝本，从零实现词法、语法、解析、编译与虚拟机。

三个目标，按优先级：

1. **嵌入成本低**：宿主用几个宏就能把 Rust 函数暴露给脚本，脚本能做的和 Rust 写的一样快。
2. **类型检查有用但不烦人**：写标注就查，不写就动态，不逼用户全程标注。
3. **可演进**：热重载、动态加载、JIT 都有明确的接入点，不是事后硬加。

### 1.2 不是什么

* **不是 Lua 的替代品**：不追求极致小的运行时，接受 16 字节 Value、接受 GC。
* **不是通用应用语言**：没有文件/网络/线程标准库，这些都归宿主。
* **不是静态类型语言**：不做泛型、不做类型推导系统、不做生命周期。标注是"额外的承诺"，不是义务。
* **不做 JIT 优先**：v1 是纯解释器，JIT 是 v2 的独立目标。

### 1.3 核心取舍速查

| 主题 | 决策 |
| --- | --- |
| 泛型 | 不做 |
| `Option<T>` 嵌套 | 不做，可空用 `T?` 标注 + 单例 `None` |
| 分支空值收窄 | 不做 |
| typed opcode | 不做（性能交 JIT） |
| 闭包捕获 | ~~不做（帧可 memcpy 为将来留门）~~ **按值快照做了一层**（ADR-082）；帧仍可 memcpy |
| 对象属性动态增删 | 不做，固定布局 |
| C# 式 get/set | 不做 |
| 继承 | 不做，接口复用靠 trait |
| 运算符重载 | 保留 6 个算术运算符，trait 化 |
| `__xx__` 魔术方法 | 不做，全部换成显式内建 trait |
| 可空标注 | opt-in：`T` 拦 None，`T?` 放行，未标注默认可空 |
| 结构类型匹配 | 只用于字段读取，不用于参数 |
| 参数匹配 | 名义类型 + trait 约束 |
| 数字类型 | `int`(i64) / `float`(f64) / `number`(兜底) |
| 字符串 | 不可变，`Rc<str>`（**待定**，见第 14 节） |
| GC | 引用计数为主 + 分代环检测（Python 式） |
| 线程 | 单线程 Vm，跨线程走 `Shared` |
| 标准库 | 极小：module / gc / reflect / math / time |
| 性能来源 | 热点下沉 Rust + FFI；JIT 为 v2 |

---

## 2. 语法

### 2.1 基线

以 Rune 0.15 的语法为蓝本（`rune-main/` 为参考实现，仅作对照，不 vendor 代码），保留下述子集。解析器、编译器、VM 全部自写。

### 2.2 特性裁剪表

| 特性 | Rua v1 |
| --- | --- |
| `use` 模块 | 保留（编译期静态解析） |
| `pub` 可见性 | 做，最小版：`fn` / `struct` / `enum` / `trait` 可标，默认私有（§6.6） |
| `fn` / 匿名函数 | 保留，匿名函数**无捕获** |
| `struct` | 保留，固定布局 |
| `enum` + `match` | 保留 |
| `trait` / `impl` | **新增**（Rune 无此特性） |
| `if` / `while` / `loop` / `for` | 保留 |
| 运算符重载 | 保留 6 个算术 + `Neg` |
| 闭包捕获 | 砍 |
| 泛型 | 砍 |
| 继承 | 砍 |
| generator / `yield` | v2，与 `async` 共用可挂起帧 |
| `async` / `await` | v2（词法是否预留见第 14 节） |
| `stream` | v2（异步迭代器，依赖 async） |
| 变参 `...` | 不做，`...` 作保留符号报错 |
| kwargs | 不做，需要时传 dict |
| 宏 | 不做，`macro` 作保留关键字；将来若做，走**编译期 AST 变换**而非 token 宏（见 §2.5） |

### 2.3 一个完整示例

```rua
use std::reflect;
use game::entity::{ Entity, Damageable };

trait Shape {
    fn area(self) -> float
}

struct Circle {
    r: float
}

impl Shape for Circle {
    fn area(self) -> float {
        return 3.14159265 * self.r * self.r;
    }
}

impl Display for Circle {
    fn fmt(self) -> string {
        return "Circle(r={self.r})";
    }
}

struct Player {
    name: string,
    hp: int,
}

impl Damageable for Player {
    fn take(self, dmg: int) {
        self.hp = self.hp - dmg;
    }
}

fn total_area(shapes: array) -> float {
    let sum = 0.0;
    for s in shapes {
        sum = sum + s.area();
    }
    return sum;
}

fn main() {
    let c = Circle { r: 2.0 };
    let p = Player { name: "Kai", hp: 100 };

    print(c);                       // 走 Display → "Circle(r=2)"
    print(total_area([c]));         // 12.566...
    print(reflect::name(reflect::type_of(p)));   // "Player"

    for f in reflect::fields(reflect::type_of(p)) {
        print(f + " = " + to_string(reflect::get(p, f)));
    }
}
```

### 2.4 关键字与保留符号

`fn` `let` `if` `else` `while` `loop` `for` `in` `break` `continue` `return` `struct` `enum` `match` `trait` `impl` `use` `self` `true` `false` `None` `async` `await` `macro` `...`

`self` 是关键字（方法内的接收者）。`None` 是单例值字面量，大写（与 Python 一致），与类型名 `None` 同形。

`macro` / `...` / `async` / `await` 是**保留关键字**：词法层认出来，parser 报"未实现"，不做语法解析。保留而不当普通标识符，是为了将来加语法时不和用户的变量名撞车。

### 2.5 宏：留口子，但不是留 token 宏的口子

v1 不做宏，理由不是"难"，是**收益在 Rua 的定位下不成立**：

* 函数是一等公民，能传能返回，"消除样板"的常见需求用高阶函数就能解决。
* 真正需要宏的是"生成大量宿主绑定样板"，而那类需求由 **Rust 侧过程宏**承担（编译期、零运行时成本、类型可检查）——`#[rua::function]` 就是它。
* token 宏（`macro_rules!` 那套）会引入第二套 pattern 匹配语法和 hygiene 规则，对脚本语言用户是纯负担。

**留的是哪一种口子**：将来若做，做**编译期 AST 变换**（`comptime fn` 收 AST 返 AST），不做 token 宏。因为 Rua 的 AST 是自研的稳定结构，而 token 宏必须再养一套 pattern 语法 + hygiene 机制，等于把语言的表面面积翻倍。

### 2.6 语句分隔：分号强制

**规则**（parser 已按此实现，有测试）：

1. `let` 语句必须以 `;` 结束。
2. 值语句必须以 `;` 结束。
3. 例外一：**块尾表达式**可以省略 `;`，它是块的值：`fn f() -> int { 1 }`（见 §2.8）。
4. 例外二：**块状表达式**（`if` / `while` / `loop` / `for` / `match` / `{ }`）自带边界，后面不强制 `;`。
5. 顶层项里只有 **`use` 需要 `;`**：`fn` / `struct` / `enum` / `trait` / `impl` 都有块边界，`use` 没有。

```rua
use std::math;                        // 必须
use game::entity::{ Entity, Damageable };
```

`use` 的分号不是形式主义：不给它终结符，就只能"按换行结束"，那会与"不做换行断句"直接冲突 —— 一旦允许 `use` 跨行写长路径，边界就说不清了。

**为什么不做"换行即断句"**：换行断句需要词法层插入虚拟分号（Go 的自动分号），规则一旦细到"什么符号结尾才断"，用户就得记两条规则——一条是语法，一条是"什么时候语法不生效"。分号强制只有一条规则，而且**漏写时的报错位置精确**，不会把两行悄悄并成一行。

**关于行首负号**：`-` 既可以是减号也可以是一元负号，纯看 token 流分不清。规则定死：

```rua
a
-1        // 报错：语句之间需要 `;`
```

parser 在遇到**行首的 `-`** 时**不接续**上一行，让语句层报"缺 `;`"。所以不会出现"两行被悄悄并成 `a - 1`"这种事。要写减法就放同一行，或者把运算符留在行尾：

```rua
a - 1     // 可以
a -
    1     // 也可以（运算符在行尾，续行无歧义）
```

这条规则只针对 `-`。`+` / `*` / `.` / `&&` 没有一元含义，行首出现时照常接续（`foo()\n    .bar()` 这种链式写法必须能用）。

### 2.7 字符串插值

语法：`"Circle(r={self.r})"`，`{}` 里是**任意表达式**。转义写 `\{` / `\}`。

**编译形态**（吸收 Rust 的"单次分配"与 Python 的"表达式内联"两个优点，去掉各自的坑）：

1. 词法把字符串切成片段：静态文本 + 表达式源码（见第 13 节行号表）。
2. 静态片段在**编译期**算好长度并进常量池 —— 不产生任何运行期拼接。
3. 每个动态片段编译成一条 `Display` 调用（`int` / `float` / `bool` / `string` 内建，其余走 trait）。
4. 拼装只分配**一次**：`总容量 = Σ静态片段长度 + Σ动态片段长度`，一次 `with_capacity`，然后逐段写入。

对比：

| 方案 | 分配次数 | 问题 |
| --- | --- | --- |
| Python f-string | 1（C 层 `join`） | 无编译期检查，`{}` 里写错运行期才炸 |
| Rust `format!` | 1 | 格式串在编译期校验，但依赖宏系统（Rua v1 没有宏） |
| Rua：语法级插值 + 编译期分段 | **1** | 不依赖宏，长度已提前算好 |

**v1 明确不做**：格式说明符（`{x:>10}`、`{x:.2f}`）。要格式化就调函数（`pad_left(x, 10)`），语言层不背格式串解析器。这条留到确认有大量需求再考虑。

**实现说明（M3 已落地）**：降糖成"各段求值到连续槽 + 一条 `ConcatN`"，由 VM 按精确总长度一次 `with_capacity` 拼出，真正的单次分配。单段插值 `"{i}"` 不走 `ConcatN`（那会多造一次中间串），直接 `ToString`。

**类型检查**：有标注时，插值表达式若能静态确定是非 `Display` 类型（比如 struct 且没有 `impl Display`），编译期报错；否则运行时退回默认格式 `<Circle#7>`（设计文档 §3.6）。

**与 `print` 的差异（ADR-009）**：`print(obj)` 会**编译期特化**成"先调 `obj.fmt()` 再打印"，所以实现了 `Display` 的对象在 `print` 下会走自定义格式。插值里的对象**不**享有这条：`"v={obj}"` 永远是 `<Circle#7>`。原因是 `ConcatN` / `ToString` 是 VM 指令，和内建 `print` 不同，指令内部没法同步跑完一帧脚本函数（详见 ADR-009 §3、§7）。

### 2.8 块的值与隐式返回

**块的值 = 最后一个不带 `;` 的表达式**（Rust 语义）。函数体的块的值就是返回值，不写 `return`。

```rua
fn classify(n: int) -> string {
    // 尾部表达式即返回值
    if n == 0 {
        "zero"
    } else {
        "nonzero"
    }
}

fn as_int(n: int) -> int {
    match n {
        0 => 1,
        _ => 2,
    }
}
```

**为什么要这个**：配合 `match` 时，`return` 会让每个分支都变成"控制流跳转"，读起来像命令式；尾部表达式让 `match` 回到"算出一个值"的本来面目。而且它跟 §2.6 的分号规则是同一件事的两面 —— 不加分号 = 有值，加分号 = 丢弃。

**规则**：

1. 尾部表达式不加 `;` → 块的值。
2. 尾部表达式加 `;` → 丢弃（`()`），返回类型非 `None` 时报"缺少返回值"。
3. `return expr;` 仍然可用，语义与尾部表达式等价，**只用于早退**：`if bad { return None; }`。
4. `if` / `match` / `{}` 都是表达式，可以出现在尾部或任何只接受值的位置。
5. `if` 没有 `else` 且用在值位置 → 类型错误（M2 报）。
6. `match` 所有 arm 的值类型必须一致（M2 报）。

**检查分两层**：

| 层 | 现在做什么 |
| --- | --- |
| 符号层（M1，已实现） | 返回非 `None` 但函数体为空 / 末尾是 `let` 且全函数没有 `return` → error。故意保守：末尾是块状表达式一律放行，宁可漏报不假报 |
| 类型层（M2） | 尾表达式类型 vs 返回类型；所有路径是否都返回（控制流分析） |

保守判定的代价是 `fn f() -> int { if c { 1 } }` 这种漏网，但它在类型检查时会被抓（`if` 无 `else` 的值类型是 `None`，与 `int` 不符）；而反过来假报会打断正常写法，代价更高。

### 2.9 模式匹配

**做**：字面量、绑定、`_`、struct 解构（含嵌套与 `..`）、or 模式、guard。

```rua
struct Point { x: int, y: int }

match p {
    Point { x: 0, y: 0 } => "origin",   // 字段写常量
    Point { x: 0, .. }    => "y axis",  // `..` 忽略其余
    Point { x, y }        => "other",   // 简写 = `x: x`
}

match n {
    1 | 2 | 3 => "small",
    4 | 5     => "mid",
    _         => "big",
}

match p {
    Point { x, .. } if x > 0 => "right",
    _                        => "else",
}
```

**不做**：范围模式 `1..=5`、`@` 绑定、切片模式 `[a, b]`、`ref`/`mut`。（枚举变体模式原先也在不做之列，ADR-028 已实现：`Suit::Hearts` 与带载荷的 `Msg::Move(a, b)` 都能匹配，见 `Rua-ADR-028-enum.md`。）

四条硬规则：

1. **or 里不能绑定变量**。`a | 2` 直接编译错误 —— 各分支的槽对不上，读到的会是脏值。Rust 的做法是"所有分支必须绑同名同类型"，Rua 不做这层校验，直接禁止。
2. **字段名写错是编译错误**，靠 `descriptor.fields` 查，不能等 `GetFieldDyn` 在运行期炸。
3. **`match` 必须穷尽**：要么覆盖所有情况，要么至少有一个不带 guard 的兜底分支（`_ => ...` / `v => ...`；不带常量的 struct 解构也算）。否则编译错误。理由是漏一个分支就是真 bug，静默退回 `None` 会把报错点推到几行之外（ADR-025 修订 ADR-010）。
4. **裸类型名 `P` 不是模式**，报"Rua 没有枚举"。

实现靠一条新指令 `IsType`（不匹配写 `false`，不抛错），和 `CheckType` 的区别是后者会抛 `TypeMismatch` —— 语义相反，不能复用。详见 ADR-010。

---

## 3. 类型系统

### 3.1 半强类型模型

四条规则，按顺序应用：

1. **函数签名强类型**：参数与返回写了标注，就在编译期检查。
2. **返回类型链式传播**：函数返回类型沿调用链借给未标注的局部变量，用于字段/方法检查。
3. **变量不标注即动态**：未标注变量不参与强类型检查，运行时装任何 `Value`。
4. **类型链断裂即放行**：遇到 FFI 动态返回、未标注函数、动态字典、`None` 时降级为动态，编译器不猜。

**关键限定**：以上分析**只产出诊断，不产出代码形态**（见第 11 节）。同一份类型信息另有第二消费者：JIT。

### 3.2 类型标注语法

```rua
fn f(a: int, b: float?) -> string
fn g() -> Player
let x: int = 1
struct S { v: int }
```

* 参数、返回、局部变量、字段都可以标。
* 类型名是小写短名（`None` 例外，与值字面量同形）：`None` `bool` `int` `float` `number` `string` `array` `dict` `object` `function`，加上用户定义的 struct / trait 名。

### 3.3 可空模型

| 写法 | 语义 | 检查时机 |
| --- | --- | --- |
| `-> Player` | 不可空 | 静态可证 → 编译期报错；链路断裂 → 运行时 `NullAccess` |
| `-> Player?` | 显式可空 | 不检查 |
| 未标注 | 默认 `object`，天然可空 | 不检查 |

* `None` 是独立的**单例值**，不是 0、不是空结构。
* 可空纯属编译期机制：不加装箱、不加 discriminant、不改 `Value` 布局。
* 赋值位置与返回位置都插运行时 None 检查（一次 tag 比较），"信任模式"只信任静态可证的部分。

### 3.4 三级匹配规则

| 场景 | 规则 |
| --- | --- |
| **字段读取** | 结构类型：`obj.field` 只看 descriptor 有没有这个字段 |
| **参数传递** | 名义类型或 trait 约束：字段形状相同**不代表**可传 |
| **优先级** | trait 声明 > 结构匹配。一个对象"有没有这个方法"不能有两个答案 |

### 3.5 trait

```rua
trait Shape {
    fn area(self) -> float
}

impl Shape for Circle {
    fn area(self) -> float { ... }
}
```

规则：

* **`self` 是显式参数**，必须写在第一个位置且**不写类型**（类型由 `impl` 的目标决定）。
  - 有 `self` → 方法，`p.area()` 与 `Circle::area(p)` 都能调，编出同一条 `Call`；
  - 没有 `self` → 关联函数（`fn new(w: float) -> Circle`），只能 `Circle::new(2.0)`。
  - 为什么强制写出来：隐式 `self` 让"这个方法要不要接收者"在签名上根本看不出来，
    而"有没有接收者"直接决定调用形态。写 4 个字符，换一个能读的签名。
  - **零运行时代价**：`self` 本来就占槽 0（`Call` 窗口的 `arg0`），显式化只是把这个事实写进语法。
* `impl Trait for Type` 必须显式实现 trait 的全部方法。**没有默认方法**。多写一个 trait 没声明的方法同样是 error。
* **trait 的声明必须在编译期可见**，否则就是"未定义的名字"，和变量未定义同等对待。可见来源只有三处：
  1. 本文件 `trait` 声明；
  2. 已加载模块导出的 trait，且被显式引入 —— `use a::Shape;`，或 `use a;` 之后写 `a::Shape`；
  3. **`.ruai` 声明**（宿主用 Rust 注册的 trait，在 Rua 侧没有源码，`.ruai` 是它唯一的声明出口）—— 这一类无需 `use`，视作预先加载。
* trait 不可见时分两种情形，不能混为一谈：
  * 名字压根没被引入 → **error**：`trait X 未定义`；
  * 名字来自 `use`，但对应模块尚未加载成功、也没有 `.ruai` → **warning** + 跳过方法检查（模块图加载失败时才可能走到这里）。
* **没有类型参数，也就没有形状上的 trait bound**。`impl Shape` 作为参数类型是**入口处的运行时检查**：读 `type_id` → 查 traits 集合 → 缺失抛 `TraitNotImplemented`。它不参与编译期推导，别指望 `T: A + B` 那种约束。
* `Self` 是 trait 内的自身类型占位符，**不是泛型**。
* 反射：`(type, trait)` 唯一确定一个 impl，`reflect.resolve` 返回提供实现的类型与方法表。

### 3.6 内建 trait

| trait | 签名 | 触发 | v1 |
| --- | --- | --- | --- |
| `Display` | `fn fmt(self) -> string` | `print`（编译期特化） | 做 |
| `Drop` | `fn drop()` | 最后一个引用消失 | 做 |
| `Add` `Sub` `Mul` `Div` `Rem` | `fn add(other) -> Self` … | 二元运算符 | 做 |
| `Neg` | `fn neg() -> Self` | 一元 `-` | 做 |
| `Index` | — | `x[i]` | 不做（array/dict 内建） |
| `Call` | — | `x()` | 不做（函数一等公民已覆盖） |
| `Eq` / `Ord` | — | `==` / `<` | 不做，struct 默认逐字段比 |
| `Hash` | — | 作 Dict 键 | 不做，键限原子类型 |

**实现现状**（ADR-027 / ADR-032 / ADR-034；与上表的差异以此为准）：

- 运算符与 `print` / `for` **按方法名**派发（`add` `fmt` `next`），不先查 trait 声明。`Eq` / `Ord` 已接入（`eq` 归 `bool`、`cmp` 归 `int`）；struct 不写 `impl` 时 `==` 默认逐字段比。
- `Drop` / `drop` **未实现**：没有回收时机，也没有语法入口（ADR-027 明确拒绝）。
- `Neg` 只对 `int` / `float` 生效，`-x` 不查方法表，所以它留在"只能靠声明"那一轨。
- 能力的定义只有一份，在 `rua-core::descriptor::BUILTIN_TRAITS`（12 条）；编译期认哪些 trait 名、运行期 `has` 判"有没有"都读它。`has` 对"有语法入口"的 9 条 trait 认方法表（ADR-034）。

两条硬规则：

* **运算符分派顺序**：先看两侧 kind 是否 `int`/`float`/`number`（快路径，永不查表）；否则查**左侧**对象 descriptor 有无 `Add`，有则走 vtable，没有抛 `TypeMismatch`。**不做** Python 的 `__radd__` 反射回退。
* **`Drop` 三条约束**：
  1. `drop` 期间对象本身有效、字段可读，但它引用的对象可能已被 drop（文档必须写明）。
  2. **禁止在 `drop` 里复活 `self`**（不许把 self 存到外部）。复活会逼出 PEP 442 式两阶段复活，v1 不做。
  3. `drop` 内抛错不中断回收，降级为 warning 打到 stderr。

`Display` 只管 `print`：`print(p)` 编译成"`Call p.fmt()` + `print`"两条指令，未实现 `fmt` 则打印 `<Circle#7>`（类型名 + arena 槽号），不报错。字符串插值里的对象不走这条路（见 §2.7），理由见 ADR-009。

### 3.6.1 "这个类型实现了 trait A 吗"能不能静态查

能，但只在一个方向上做：**类型是具名的、trait 可见的、impl 集合已知**时，检查是确定的；其余一律放行。

| 场景 | 判定 | 做法 |
| --- | --- | --- |
| `impl A for T` 里 A 的签名 | 静态 | 已有：方法全实现、不多不少、参数个数一致 |
| `f(x: impl A)` 传参，实参静态类型是 `T` | 静态 **已实现（M2）** | 查全程序 impl 表，缺则 error `` `T` 没有实现 trait `A` `` |
| 变量标注 `let s: A = ...` | 静态（M2.5） | 同上 |
| `x` 静态类型是 `int` / `array` / 未标注动态值 | **不查** | 类型链断了就放行（§3.1 第 4 条） |
| "既是 A 又是 B" 的交集约束 | 不做 | 没有泛型就没有写 bound 的地方；真需要就定义 `trait AB: A + B` 的空复合 trait，由 impl 承担 |

**实现要点**（`rua-analysis`）：

- **离得最近的一格已经落地**：`f(x: impl A)` 传参时，若实参静态类型是 `Ty::Named(T)`，查 `(A, T)` 是否在 impl 表里；不在就报 error，附 note 说明"写在任一已加载模块里都算数"。
- impl 表是**全程序**的（`ExternalSymbols.impls`），由模块图把**所有已加载模块**的 `symbols.impls` 汇总后统一下发。不能只看直接依赖：`impl A for T` 可以写在第三个模块里，只看依赖会假报。
- 按需加载让这张表**完备**：没被 `use` 到的模块这次编译里不存在，它的 impl 也不算数——运行期也确实用不到它，所以报错不是误报。
- 有依赖模块**加载失败**时（`assume_complete == false`）整项检查关闭，宁可漏报。这条纪律写在 §3.1 表头：假错误比没有检查更伤。
- 为了能回答这一问，未标注变量若推导出**具名类型**会保留在作用域里（`let c = Circle { r: 1.0 };` 的 `c` 仍是 `Named("Circle")`）。它**不参与**任何强检查——算术、条件、赋值对 `Named` 一律放行——保留它只为 trait 约束与 JIT 标注。

```rua
trait Shape { fn area(self) -> float }
struct Circle { r: float }
impl Shape for Circle { fn area(self) -> float { 3.14 } }
struct Square { side: float }

fn show(s: impl Shape) { print(s); }

fn main() {
    show(Circle { r: 1.0 });   // ok
    show(Square { side: 1.0 }); // error: `Square` 没有实现 trait `Shape`
}
```

示例见 `examples/bounds/`。

**为什么不做"类型系统级的 bound"**：Rua 没有类型参数，`impl Shape` 是**参数类型**而不是约束子句，检查点在入口（运行时 `TraitNotImplemented`）。把 trait 当约束用会引入"泛型单态化 / 字典传递"这一整层，与"半强类型 + JIT 标注"的定位冲突——需要静态分派时，用具体的 struct 类型写重载即可。

**为什么静态那一格值得做**：它抓的是"忘了写 impl"这一类真 bug，代价只是一次表查询，且不会产生假错误（具名类型 + 可见 trait 的 impl 集合在编译期是确定的）。

### 3.7 类型检查点汇总

| 位置 | 编译期 | 运行时 |
| --- | --- | --- |
| 参数 | 静态可证则查 | 被调方入口 `CheckType` |
| 返回值 | 静态可证则查 | 返回前 `CheckType` |
| 局部变量标注 | 静态可证则查 | 赋值后 `CheckType` |
| 字段 | 结构检查（存在性） | 类型由 descriptor 保证，不查 |
| `T` 位置的 `None` | 静态可证则报错 | `CheckNotNone` |
| 函数类型的**形状**（§3.7.1） | **查**（ADR-020） | 不查 |

### 3.7.1 函数类型：`function(...) -> T` 的形状是契约（ADR-020）

```rua
fn map(f: function(int) -> int, xs: array) -> array { ... }
fn apply(cb: function(string, int)) -> int { ... }
fn nullable(cb: function(int)?) -> int { ... }       // 可空函数值
fn bare(f: function) -> int { ... }                  // 不写形状：只要求是函数
fn note(f: "function(int) -> int") -> int { ... }    // 纯注解：连"是函数"都不假设
```

**三档，区别只在"编译器知道多少"**：

| 写法 | 编译器知道 | `apply(wrong_shape)` |
| --- | --- | --- |
| `f: function` | 它是函数值 | **报** |
| `f: function(int) -> int` | 函数值 + 形状，**形状参与检查** | **报** |
| `f: "function(int) -> int"` | **什么都不知道** | **不报** |

第二档是"类型 + 契约"，第三档是"纯注释"。原来的第二档只数括号、把形状丢掉，
理由是"半截的检查比没有检查更伤人"；反过来同样成立——**标了形状却不查，等于
假称有检查**。ADR-020 改掉了这一档。

**形状怎么比**：参数个数必须一致，逐位比类型，返回类型也比。未标注的位置是
`Dynamic`，`compatible` 一律放行——所以 `fn f(x)`（参数没标类型）和闭包
（返回类型没有标注位置）都能通过 `function(int) -> int`。

**为什么第三档连括号都不配平**：字符串是词法层的原子，parser 拿到一个 token
就完事，内容一个 token 都不解析：

```rua
fn map(f: "function(intt, 名字, 123, ->, :: ) 没闭合", xs: array) -> array { xs }
```

`check` 通过。唯一的要求是它得是个合法字符串字面量。

**为什么不做更深的检查**（变型、高阶推理）：那需要类型参数，而 Rua 拒绝泛型。
`function(Animal)` 能不能接 `function(Dog)` 这类问题没有位置回答。

| 情形 | 行为 |
| --- | --- |
| `apply(wrong_shape)`，形状对不上 | **报** |
| `apply(1)`，参数是 `function(...)` | **报**。`function` 是类型，与 `int` 同级 |
| `apply(1)`，参数是 `"..."` | **不报**。纯注解，编译器什么都不知道 |
| `let g: function(int) -> int = add;` | 通过（`add` 是函数值）；`= 1` 报错 |
| 形状里写错字（`function(intt) -> intt`） | **不报**。`intt` 当未知类型名（"未知名不猜"） |
| 形状里塞非类型（`->`、`::`、数字） | **报**。参数表是真解析，不是自由文本 |
| 括号没闭合 | 报**一条**（可解析性下限，不是合法性检查） |
| `as function(int) -> int` | 运行期只验"是函数"（`0x10A`），不验形状 |
| 跨模块的函数值 | 拿不到 `FnSig`，按 `function` 处理（不查形状） |

**`.ruai` 里同样适用**：接口文件里的形状也参与检查。

---

## 4. 值的表示

### 4.1 布局

```rust
pub enum Value {
    None,
    Bool(bool),
    Int(i64),
    Float(f64),
    Number(GcRef),   // 动态数字兜底
    Str(GcRef),      // 不可变字符串
    Array(GcRef),
    Dict(GcRef),
    Object(GcRef),   // 固定布局用户对象
    Func(FuncRef),
    Type(TypeId),    // 类型 / trait 的一等值
    Future(GcRef),   // 预留，v1 不实现
}
```

* **尺寸 16 字节**（8 字节 payload + 判别对齐），`size_of::<Value>() == 16` 由测试钉死。
* 寄存器槽位 16 字节；栈帧按函数实际槽数分配（**不许固定上限**，见 §8.4）。
* 不用 NaN-boxing：第一版优先可调试性，`Value` 是唯一需要替换的类型。

### 4.2 判别信息分两层

| 层 | 宽度 | 内容 |
| --- | --- | --- |
| `Value` 的 kind | u8（enum discriminant） | `None/Bool/Int/Float/Number/Str/Array/Dict/Object/Func/Type/Future` |
| 堆对象的具体类型 | `u32`（`ClassDescriptor.type_id`） | 用户 struct、宿主类型、内置容器 |

指令分派只 match 10~12 路 kind；具体类型走第二层查描述表。用户类型数量不受 8 位限制。

### 4.3 引用形态

* 值里存 `GcRef` = **arena 索引 + 代际位**，不存裸指针。代际位用于检测悬垂；v1 不做压缩，代际恒 0。
* 对象头统一：`ref_count: Cell<u32>` + `GcHeader`（链表前后、generation、flags）。RC 与 tracing 共用同一个头，布局一致。

### 4.4 数字类型与算术

| 语言层名 | Rust | 形态 | 用途 |
| --- | --- | --- | --- |
| `int` | `i64` | 内联 | 快路径 |
| `float` | `f64` | 内联 | 快路径 |
| `number` | 堆对象 | 任意 Rust 数字 | 仅边界兜底 |

* **不做 i32/i64 并存**，窄类型只在 FFI 边界转换。
* 算术矩阵 3×3，热格 `ii`/`ff`/`if`/`fi`；`number` 分支拆箱后回落到 `ii`/`ff`。
* `number` 不得成为常态：只在 FFI 返回值与动态隐式转换处产生；纯整型循环的指令流中 `number` 分支命中数必须为 0（有 bench 验收）。
* **语义三条**：
  1. 整型除法截断：`1 / 2 == 0`，整型除零报错；浮点除零得 `inf`。
  2. 整型溢出：**一律报运行时错误**（`ErrorKind::Overflow`），debug 与 release 一致，不 wrap、不 saturate（ADR-033）。消息带两个操作数，例如 `` `9223372036854775807 + 1` 超出 64 位整数范围 ``。
  3. 混合运算提升 `float`；`|i64| > 2^53` 有精度损失，不报错不告警（文档必须写明）。

---

## 5. 对象模型

### 5.1 固定布局

* 对象一旦创建，字段集合与内存偏移定死，**运行时不支持增删**。
* 字段偏移编译期算好（布局层面），但访问一律走运行时查表（§11 的后果，见 §5.3）。
* 需要任意键值的松散结构，显式用 `Dict`。
* **无继承**：struct 之间没有父子关系。

### 5.2 ClassDescriptor

```rust
pub struct ClassDescriptor {
    pub type_id: u32,
    pub kind: TypeKind,                 // Struct | Trait | Builtin
    pub name: SymbolId,
    pub size: u32,                      // 字段区字节数
    pub layout_hash: u64,               // 字段名+顺序+类型哈希，热重载比形状
    pub module: ModuleId,               // 归属模块，卸载/重载用
    pub fields: &'static [FieldDesc],   // { name, offset, kind }
    pub methods: &'static [MethodDesc], // { name, func, has_self }
    pub traits: &'static [TraitImpl],   // { trait_id, vtbl: &'static [FnRef] }
    pub gc_layout: GcLayout,
    pub finalizer: Option<FnRef>,
}

pub struct GcLayout {
    pub may_cycle: bool,           // 是否可能成环 → 是否进 GC 链表
    pub ref_slots: &'static [u32], // 引用类型字段的相对偏移
}
```

* descriptor 的生命周期是**进程级**，不随模块卸载释放（§6.5 的前提）。
* 同形状对象共享同一份 descriptor。

### 5.3 字段访问

`tag → descriptor → 字段表 → 槽位`，不走对象内部哈希。

* v1 **没有**静态偏移版指令，一律 `GetFieldDyn` / `SetFieldDyn`（名字查表）。
* 唯一例外：对象字面量构造用 `InitField` 按槽号直填（见 §5.6 与 §8.5）。
* 字段不存在 → `FieldNotFound`，带 span。

### 5.4 Dict

* 唯一走哈希的类型。**值可以是任意 `Value`**（含 object / array / dict）。
* **键限** `None / bool / int / string`。
  * 排除 `float`：`NaN != NaN`、`0.0 == -0.0` 但位模式不同，会出现"哈希相等与 `==` 相等不一致"，查表不可预测。
  * 排除 `object`：需要用户自定义 `Hash`，v1 没有。
  * `true` 与 `1` 是**两个不同的键**，不做 Python 那种隐式等价。
* 缺键读返回 `None`（不报错）；要区分"没有"和"存了 `None`"，用 `dict.has(k)`。
* 字面量 `#{ k: v, ... }`。用 `#{}` 不用 `{}`：后者已经是块表达式，让 parser 看到第一个 `:` 才能判定的回退代价太大。

**实现：Python 3.6+ 的 compact dict**

两个数组分工，这是整个结构的全部：

| 数组 | 内容 | 作用 |
| --- | --- | --- |
| `entries` | 按插入顺序排的 `{hash, key, value}` | 迭代就是连续内存走一遍；顺序免费得来 |
| `indices` | 长度 2 的幂的稀疏表，存 `entry 下标 + 1` | 哈希查找；`0` 空槽，`TOMBSTONE` 删过 |

* 探测用 CPython 的伪随机序列 `i = (i*5 + perturb + 1) & mask`，`perturb >>= 5`。纯线性探测在长链上会退化。
* 负载因子 2/3，满了就翻倍重建 `indices`（`entries` 不动）。
* 删除：`indices` 那格改墓碑，`entries` 那格标 `live = false` 并记进空闲表。**删了再插同一个键会回到原位**，与 Python 一致。
* 哈希：`int` 走 FxHash 式乘法散列，`string` 走 FNV-1a。**不用 SipHash** —— key 来自脚本自己，没有"外部输入构造碰撞"的威胁模型。

为什么不引 `indexmap`：它就是这套思路的 Rust 实现（原名 `ordermap`，文档里写明"inspired by Python 3.6's new dict implementation"），但工程约束是零外部依赖。`indexmap` 真正快的地方是 `hashbrown` 的 SIMD 探测，不是这个布局；布局部分自己写不到 300 行。

### 5.5 Array

* 字面量 `[a, b, c]`，`Op::NewArray` + 逐个 `ArrayPush`。
* 方法（VM 内建，不是 descriptor）：`len` / `push` / `pop` / `contains` / `insert` / `remove`。
* `array` 没有 `ClassDescriptor` —— 它的方法是语言运行时的一部分，和 `print` 同级。方法名在 `CallMethodDyn` 里按字符串查 VM 的固定表，找不到就报错并列出可用的。
* 越界一律报 `IndexOutOfBounds`（带长度）；`pop` 空数组返回 `None`（不报错，和"取不到"语义一致）。

**容量策略：用 `Vec` 的 2 倍增长，不抄 CPython 的 1.125 倍。**

CPython 的 `newsize + (newsize >> 3) + 3`（约 1.125 倍）是为了省内存：它单独 realloc `ob_item`，glibc 常常能原地扩。代价是更多次 realloc。Rust 的 `Vec` 2 倍增长摊还成本更低，而脚本数组的常态是"一次性长到最终长度" —— 省下的内存换不来那次额外的 memcpy。

真正值得抄的是"小数组内联"（`SmallVec` 那类），但那是另一个方向，且会让 `Value` 变复杂，v1 不做。

### 5.6 构造

用字面量，**编译器不生成任何构造函数**：

```rua
let c = Circle { r: 1.0 };
```

* 指令序列固定：`NewObject descriptor` → 逐字段 `InitField`。
* 字段**全部必填、全部可读**（v1 无可见性修饰）。
* 没有重载：多套构造 = 多个不同名的工厂函数（`circle_unit()` / `circle(r)`）。
* 需要参数校验就写工厂函数；要强制不变量需"私有字段 + 强制构造器"，属 v2（涉及可见性设计）。
* 性能：工厂返回类型标注为 `-> Circle` 时，后续字段访问与字面量构造无差异。

### 5.7 方法调用与分派

**`self` 是显式参数**，占槽 0，没有特殊语法糖（§3.5）。由此：

* `impl` 里写了 `self` 的函数是**方法**；没写的是**关联函数**，只能 `Type::f(...)` 或 `module::f(...)` 调。
* `p.take(30)` 与 `Player::take(p, 30)` 编出**同一条** `Call`（`arg0` 就是接收者）。VM 不知道哪边是语法糖。
* 关联函数当方法调（`p.new(2)`）→ 编译期报错，带"它是关联函数"的说明。

分派两种，都在编译期定死用哪个：

| 接收者静态类型 | 指令 | 怎么找函数 |
| --- | --- | --- |
| 已知（`Ty::Named`） | `Call` | 编译期按末段查 `impl` 表，写全局函数下标 |
| 推不出（数组元素、`Dynamic`、参数标注为 `array`） | `CallMethodDyn` | 运行期按 `descriptor.methods` 里同名且 `has_self` 的那条 |

`CallMethodDyn a, b, aux`：`a` 是返回值槽，`b` 是 argc（**含**接收者），`aux` 是方法名 `SymbolId`，接收者必须在 `a+1`。

关键取舍：**descriptor 的 `methods` 装的是该类型所有 impl 的方法**（`impl T` 和 `impl Trait for T` 混在一起），所以动态分派只按名字查，不需要 `trait_id` 也不需要 vtbl。代价是同名方法不能共存（v1 本来就不允许重载）。

---

## 6. 模块系统

### 6.0 文件布局

一个模块 = 一个 `.rua` 文件，路径即模块名：

```
game.rua          →  game
game/entity.rua   →  game.entity
game/entity/item.rua → game.entity.item
```

**采用"模块文件 + 同名目录"**（Rust 的第二种），不用 `mod.rs`：

| 方案 | 结论 |
| --- | --- |
| `game/mod.rua` + `game/` | 不用。`mod.rs` 这个文件名是特殊规则，编辑器标签、搜索结果里都认不出它是谁 |
| `game.rua` + `game/` | 采用。文件名就是模块名，目录名就是模块名，两条规则同形 |
| 只有 `game/entity.rua`，没有 `game.rua` | **合法**。模块按路径寻址，不要求父模块存在 |

三点推论：

1. **`mod` 声明是可选的**。`use game::entity;` 直接按路径找文件，不需要谁"把子模块挂上来"；写 `mod entity;` 则是显式声明"内容在这个路径的文件里"。两种写法加载同一份文件（ADR-078）。Rust 里"文件存在但忘了写 `mod`"这个经典坑在 Rua 不存在。
2. **父子有单向特权**：子模块能看见父模块（及祖先）的私有项，父看不见子的私有项。要反过来用就 `use` 子模块（ADR-078 修正了本节的旧推论）。
3. 误写成 `game/mod.rua` 时，诊断会点名建议改名 —— 这是迁移成本最低的一句话。

**内联 `mod` 与文件模块同构**（ADR-078）：

```
a.rua               → 模块 a
a/b.rua             → 模块 a.b
a.rua 里的 mod b { }  → 模块 a.b（同一个模块，两个来源互斥）
main.rua 里的 mod a { } → 模块 a（入口文件坐在 crate 根，唯一的根特例）
```

内联写法里 `use` / `pub` / 嵌套全部按模块语义走 —— 它不是文本前缀，而是真模块节点。
全限定名就是模块树路径（`a::b::f`），不带父文件的额外前缀。

**包根下还有两个约定目录**（可选的，有就用，没有就当空）：

```
main.rua          入口
ruai/             接口声明：`ruai/*.ruai`
ruac/             编译缓存：`ruac/*.ruac`
```

| 目录 | 放什么 | 谁读 |
| --- | --- | --- |
| `ruai/` | 宿主绑定与外部 trait 的 `.ruai` 声明 | `rua check`、编辑器/LSP、绑定生成；`run` 也读（见下） |
| `ruac/` | 模块的字节码缓存（按 revision 校验） | `rua run` / `rua check`，且**只在 `--cache` 时** |

三条约定：

1. **`.ruai` 全部自动加载**，不需要一个个 `--stub`。一个宿主绑定一个文件，文件名只给人看——`.ruai` 本来不带模块名，解析上它们并入同一张 prelude 表。收进目录的唯一理由是它一多就散。
2. **`.ruac` 只有一个位置**：`<包根>/ruac/`。缓存是能力不是默认（§6.3），`--cache` 才启用；缓存目录固定下来，就不会出现"三份缓存各自真假难辨"。
3. **两者都不进发行包**。`.ruai` 是开发期资产：宿主在运行期用注册接口提供真实函数与 trait，不读 `.ruai`。`.ruac` 是可选加速，删了下次重编而已。`.gitignore` 里忽略 `ruac/`。

**为什么缓存目录要固定成 `ruac/` 而不是散在 `.rua` 旁边**：缓存和源码必须能一眼分开——`game.rua` 与 `game.ruac` 并排放，`ls` 出来全是成对文件，还容易被误提交。目录形态让"这是产物"这件事本身可见。

### 6.1 `use` 语义

```rua
use std::gc;                              // 只绑模块名
use game::entity::{ Entity, Damageable }; // 绑两个符号
use game::entity::Entity as E;            // 绑一个符号 + 改名
```

* 路径分隔符是 **`::`**，不是 `.`。`.` 只用于字段访问与方法调用（`obj.field`、`x.area()`）。写 `use a.b` 会直接报错「路径分隔符是 `::`，不是 `.`」。（本文档有些表格把模块写成 `std.gc`，那是模块概念名；源码里一律 `std::gc`。）
* 逻辑路径 `game::entity` 对应文件 `game/entity.rua`；`std` 是**内建命名空间**，不去磁盘找文件，由 `rua-std` 提供。
* **所有 std 模块都要 `use`**，没有隐式可用的模块。
* `use` 在**编译期**解析：编译器顺着模块图静态解析符号与类型。编译一次产物驻留内存，后续 `use` 直接用缓存。

**路径首段的三种前缀**（ADR-078）：

| 写法 | 起点 |
| --- | --- |
| `use a::f;` | 裸首段 = crate 根，等价 `crate::a::f` |
| `use crate::a::f;` | crate 根（`main.rua`） |
| `use self::f;` | 当前模块 |
| `use super::f;` | 父模块；`super::super::f` 逐级 |

`crate` / `super` 是**上下文关键字**（只在路径首段有特殊含义），`self` 复用现有关键字。
这三条前缀在解析后被一次性折成"从 crate 根起的绝对路径"，之后的环节只认绝对路径。

**通配只向上看**（ADR-078 补遗）：`use self::*;` / `use super::*;`（可 `super::super::*`）/ `use crate::*;` 合法。
它做三件事：登记目标模块的项（祖先的项本来就裸名可见，这条主要是声明依赖与 emit 的短名表）、
把目标模块的**直接子模块名**绑成别名（`use super::*;` 之后 `c::f()` 落到 `a.c::f`）、
把目标模块的**子树**（`pub` 的）并进外部表。通配是**填空**语义：只补本模块没有的名字，
撞上已有声明既不报错也不覆盖，所以 `use self::*;` 基本等于空操作。
横向的 `use a::*;` 仍然拒绝（理由见本节末）。

**三种形态的区别，是最容易踩的地方**：

| 写法 | 绑定了什么 | 之后能裸用 `Shape` 吗 |
| --- | --- | --- |
| `use a;` | 只有模块名 `a` | 不能。要么写 `a::Shape`，要么补一条 `use a::Shape;` |
| `use a::Shape;` | 符号 `Shape` | 能 |
| `use a::{ Shape, Circle };` | 两个符号 | 都能 |

`use a;` **不会**把 `a` 里的符号倒进当前作用域。理由：模块里动辄十几个声明，全倒进来之后"这个名字哪来的"就不可追，而查找成本全落在读代码的人身上。模块级 `use` 保留的唯一价值是声明依赖 + 提供限定名（`a::Shape` 自带出处，等价于已引入）。

**`use a::b;` 里 `b` 是模块还是项**：语法层不判断（同一个写法两种都可能），交给名字解析——`a::b` 若是一个**已加载模块**就绑模块，否则就是 `a` 里的项 `b`。所以深层模块要绑，写 `use a::b;`；要引项，写 `use a::b::X;`。歧义时按"模块优先"。

**可见性的三个来源**（`rua-analysis` 的 `external_visible`）：

1. `.ruai` / 宿主注册的 prelude —— 无需 `use` 即可见（它就是"预先加载好的声明"，ADR-006）
2. `use a::Shape;` —— 按名引入（含 `as` 别名，别名只改本地名，查表用原名）
3. `use a;` 之后写 `a::Shape` —— 限定名自带出处

三者都不是 → 未定义的名字，和变量一个待遇。跨模块解析回来的 trait / struct 会立刻参与检查（不再是 warning 档），限定名也一样，不存在"写全名就跳过检查"。

**为什么不支持 `use a::*`**：通配让名字来源不可追，且和"显式可见性"的设计目标直接冲突。要省事就 `use a;` + 限定名。
向祖先看的通配（`self::*` / `super::*` / `crate::*`）是例外，因为那些名字本来就在作用域里、只是没写出来；从不相干的模块整片捞名字才是本设计拒绝的形态。

**模块图的三条行为**（已实现于 `rua-analysis::graph`）：

| 情形 | 行为 |
| --- | --- |
| 依赖存在 | 递归加载 → 拓扑序 → 用被依赖模块的导出表做检查 |
| 依赖缺失 | `error: 模块 X 未找到`，位置指向那条 `use`；其余模块继续分析 |
| 循环依赖 | 按 SCC 判定：只有声明的环放行（记为"声明环"），环内有初始化代码才是 `error: 初始化环` |

**加载失败分三类，不合并**（见 §6.2）：`NotFound` 可继续，`Io` / `Refused` 必须中断——只不过中断的是"继续用这个名字"，不是整个编译过程，好让一次报出所有问题。

### 6.2 加载器（唯一的跨平台 IO 抽象）

```rust
pub trait ModuleLoader {
    fn load(&self, path: &str) -> Result<ModuleSource, LoaderError>;
    fn exists(&self, path: &str) -> bool;
    /// 诊断里显示什么路径（默认 `{path}.rua`；`FsLoader` 给真实磁盘路径）
    fn display_path(&self, path: &str) -> String { format!("{path}.rua") }
}

pub struct ModuleSource {
    pub path: String,        // 规范化逻辑路径，用于去重与诊断
    pub text: String,
    pub revision: Revision,  // 不透明版本号，参与缓存 key
}

pub enum LoaderError { NotFound, Io(String), Refused(String) }
```

四条约束：

1. **必须是 Rust 侧注入的 trait object，不能是脚本回调**：`use` 发生在编译期，那时脚本还没跑起来。这是全语言唯一无法脚本化的扩展点。
2. **必须同步**：编译期没有 await。宿主若跑在 tokio 上，自己在编译前把文本预取进 `MemoryLoader`。
3. **三类错误不许合并**：`NotFound` 可继续编译（一次看到所有缺失模块），`Io` / `Refused` 必须中断。合并会让热重载失败变成静默。
4. **编译期与运行时共用同一个 loader 实例**，否则 `module.load` 会拿到"另一个版本"的源码。

默认实现 `FsLoader`：`std::fs`，路径统一成 `/`，`revision` = 文件内容 blake3。

### 6.3 缓存：**是能力，不是默认行为**

编译器**默认不读也不写缓存**，每次 `use` 都重新编译。缓存是一个显式的对象，宿主决定要不要接：

```rust
let mut cache = CompileCache::new();
let mut cc = Compiler::new(loader).with_cache(cache);   // 不接就没有缓存

cc.compile_path("game.entity")?;                        // 命中就跳过 lex/parse/check/codegen
```

* 缓存 key = `(规范化路径, revision)`。
* **不用 mtime**（git checkout、同步盘、时钟回拨会让它撒谎）；也不用"路径 + 内容哈希"（自定义 loader 的源码可能来自网络/数据库，没有路径语义）。
* 磁盘缓存（`.ruac`）同理，**只有宿主显式开启才读写**，编译器不做隐式落盘。理由：隐式缓存会让"改了代码但跑的是旧的"变成最难查的一类 bug，这种能力必须由使用方主动承担。
* 命中判定严格：`format_version + feature_fingerprint + revision` 三者全等才算命中，任一不符就丢弃重编，不做"尽力而为"的兼容。

### 6.4 循环依赖：允许声明环，禁止初始化环

**规则一句话**：`use` 形成的图里，环本身不是错误；错的是"环上有代码要在模块加载时执行"。

判定用 SCC（Tarjan），一次求出所有强连通分量，而不是做路径搜索：

| SCC 的内容 | 结论 |
| --- | --- |
| 只含声明（`fn` / `struct` / `enum` / `trait` / `impl`） | **合法**，记为一个"声明环"，不出诊断 |
| 含模块加载时必须执行的项（顶层 `let`、全局初始化） | `error: 初始化环`，只报一次，指向环内第一条初始化项 |

**为什么这样切**：函数体是惰性的，`use` 只提供名字可见性。`a` 和 `b` 互相 `use` 时，两边都能看到对方的 `fn` / `trait` / `struct` 签名——这些都是编译期就能确定的东西，没有任何"半成品模块"要在运行期补。真正无解的只有初始化顺序：两个模块都要在加载时跑一段代码，谁先跑都不对。所以分界线不是"有没有环"，而是"环上有没有加载期副作用"。这也正是 Go 的 `init` 顺序问题、Python 的 `AttributeError: partially initialized module`，Rua 用编译期诊断把它们挡掉。

**符号解析不受环影响**：模块图先完整加载（环里的模块全部登记，`State::Visiting` 再次命中时返回 `Dep::Cycle` 而不报错），再做两遍分析——先收集所有模块的导出符号，然后按依赖建外部符号表复查。环内的 trait 与 impl 因此照常互查，不会因为"还没分析完"就放行（反例：`impl` 多写一个方法必须照样报错，已由测试 `cycle_with_cross_module_trait_and_impl_is_checked` 守住）。

**代价与约束**：

* 环不做拓扑排序，`ModuleGraph.order` 在环上按 DFS 完成顺序落，不承诺"被依赖者在前"。跨模块编译（M3）要按 SCC 收缩成 DAG 再排。
* 编译期缓存（§6.3）的 key 是单模块 revision，环内一个模块改动无法让邻居失效。M2 还没有把 `CompileCache` 接进模块图路径，所以暂不暴露；M3 接入时必须用 SCC 级 revision 而不是单模块 revision。
* `has_init_code` **故意不写通配分支**：将来给 `Item` 加变体，这里会编译失败，强迫先回答"它是不是加载时执行的代码"。这不是防御性代码，是把一个容易忘的语义问题钉在类型系统上。

**能不能既允许又禁止某种环**——可以，而且判据只有上面那张表：同一 SCC 内只交换类型与函数签名 → 放行；引入模块级可执行语句 → 拒绝。用户若还想更强（比如禁止 `a` 与 `b` 互相 `use` 但允许 `c` 单向引入二者），那属于工程规约，交给 lint 层，不进编译器语义。

### 6.5 卸载与热重载

| 操作 | 语义 |
| --- | --- |
| `unload` | 从注册表摘除 + 标记 `stale`。**不释放内存**：已存活对象持有 descriptor，而 descriptor 是进程级的 |
| `reload` | 重新编译，比对 `layout_hash`。形状未变 → 原地换函数体，旧对象继续可用；形状变了 → 旧对象访问报 `StaleObject`，不踩内存 |
| 真正释放 | 等引用计数归零 |

### 6.6 `pub`：默认私有

模块的默认立场是"关着的"：**没写 `pub` 就出不了这个模块**。

```rua
pub fn start() -> int { 1 }       // 可跨模块
fn internal() -> int { 2 }        // 只能本模块用

pub struct Entity { id: int }
pub enum State { Idle, Busy }
pub trait Damageable { fn take(self, dmg: int) }
```

规则与边界：

| 项 | 能不能 `pub` | 说明 |
| --- | --- | --- |
| `fn` / `struct` / `enum` / `trait` | 能 | 唯一的四个项级可见性单位 |
| `mod` | 能 | 控制**路径可达性**（ADR-078 补遗）：`mod b;` 只在父模块子树内可用，`pub mod b;` 才能被外部路径穿过。逐段生效，`pub mod c` 挂在私有 `mod b` 下面仍不可达 |
| `impl` | 不能，写了报错 | impl 不占名字；它是**类型的能力**，跨模块分派时合并所有模块的 impl 表（M3） |
| struct 字段 | v1 不做 | 字段随类型。将来要逐字段控制再引入 `pub` 字段 |
| trait 方法 | 不做 | trait 方法恒为接口的一部分 |
| `.ruai` 里的声明 | 不需要 | 接口文件本来就是公开面，`from_stub_source` 全部视为 prelude |

**报错要分清两种错因**，这是私有的主要价值所在：

| 情形 | 诊断 |
| --- | --- |
| 模块里根本没有这个名字 | `` 模块 `a` 里没有 `X` `` + note「检查名字拼写；模块里只有带 `pub` 的声明能跨模块使用」 |
| 有，但没 `pub` | `` `a::X` 是私有的（定义处没有 `pub`） `` + note「默认私有：在声明处加 `pub` 才能跨模块使用」 |
| 模块存在，但没 `pub mod` | `` 模块 `a.b` 是私有的（`mod b` 没有 `pub`） `` + note「要跨模块使用它，把声明改成 `pub mod`」 |

两者修法完全不同：一个是拼错了，一个是忘了开。所以不能把私有项"藏起来装作不存在"——那会把两类错因压成一条信息量最低的提示。

**实现方式**：`ExternalSymbols.exports: HashMap<String, ModuleExports>` 按模块记录导出面（`names` / `private` 两个集合）。合并式的 `traits` / `structs` / `fns` 只能回答"这个名字在不在"，回答不了"它在哪个模块"——而诊断必须知道归属，否则一句 `use a::X` 就能被隔壁模块的同名项骗过去。

`.rua` 的 `use` 处即时报，`.ruai` 声明全进 prelude，不参与这套判断。

**为什么默认私有而不是默认公开**：默认公开等于模块化只做了一半 —— 只要 `use` 对了，任何内部辅助函数都是公开 API，`std` 尤其危险（实现细节会变成兼容性包袱）。默认私有与"`use` 必须显式"是同一个立场：**跨边界要写出来**。

**代价**：每个要被外部用的声明多 4 个字符。这个代价用一次就能记住，而"私有泄漏"是那种上线三年后才发现、且不敢改的债。

---

## 7. 内存管理

### 7.1 总体：标记-清除

**M3 实现的是标记-清除（mark & sweep），不是引用计数。**

早期设计写的是"RC 为主 + CPython 式分代环检测"，落地前推翻了，理由三条：

1. **成本位置错了。** RC 的代价摊在每一条指令上（每次赋值都要 `inc`/`dec` 加一次分支判断），而这个 VM 的全部性能目标就是"一条指令多少钱"。标记-清除把成本集中成一次扫描，摊到每次分配上大约是一次标记位访问 —— 便宜一个量级。
2. **环免费。** RC 必须额外挂一套环检测才能处理环；标记-清除天生处理环，省掉整章算法（S 集、减法、传播）和它带来的全部不变量。
3. **表示更小。** RC 要在每个对象头上挂 `ref_count` + 侵入式链表指针 + 分代号。标记-清除只需要一个 `GcRef`（`index + generation`），对象头里什么都不用加。

代价是"对象死亡到实际释放之间有延迟"，以及"峰值内存略高于实时需求"。脚本语言的场景可以接受，这与"偏轻量"的方向一致。

`rua-core/src/gc.rs` 里那套 `Thresholds { gen0, gen1, gen2 }` 是 RC 方案留下的，**已不参与决策**，等清理时删掉。

### 7.2 对象表示

所有堆对象住在四个 `Arena<T>` 里，按类型分：

| arena | 类型 | 说明 |
| --- | --- | --- |
| `strings` | `String` | 字符串。不用 `Arc<str>`：单线程 VM 里没人共享，而 `Arc` 每次构造都多分配一次 |
| `arrays` | `Vec<Value>` | 数组 |
| `objects` | `Object` | struct 实例 |
| `dicts` | `Dict` | 字典 |

`GcRef` 是 `{ index: u32, generation: u8 }` 打包成一个 `u64`，语义上等价于"带标签的槽号"。

**`GcRef` 不含 arena 标签**，这是刻意的：判类型只看 `Value` 的 variant（`Value::Str` 必然在 `strings` 里）。所以任何"只拿到 `GcRef` 就想查内容"的接口都是错的，必须同时拿到 `Value`。

`Arena` 的关键属性：

* `insert` 优先复用 free list 里的空洞，否则追加。
* `remove` **不清槽**（结构体标记为 `None`），并把 `generation` 自增一位（`wrapping_add`）。旧 `GcRef` 因此自动失效 —— 访问它会拿到"引用已失效"，这是可诊断的错误，不是未定义行为。
* `slots()` 返回总槽位数（含空洞），`iter_ids()` 迭代存活引用。
* 槽位表**只增不减**。

### 7.3 标记

从根出发做可达性遍历，工作栈是 `Vec<Value>`，四个 arena 各有一张 `Vec<bool>` 位图（长度 = `slots()`）。

展开规则：

* `Value::Str` → 标位图，无子节点。
* `Value::Array` → 标位图；首达时把元素全部压栈。
* `Value::Object` → 标位图；首达时把 `fields` 全部压栈。
* `Value::Dict` → 标位图；首达时把每个键和值都压栈。
* `Value::Number` / `Value::Future` → 目前没有任何代码能造出这两个值（`number` 兜底盒与 async 都还没实现），跳过。它们各自的 arena 落地时必须在这里补分支。

### 7.4 清除

标记完成后，四个 arena 各自 `iter_ids()` 一遍，收集未标记的引用再逐个 `remove`。**先收集再删**，避免边遍历边改。

`remove` 会让代际自增，所以任何"漏标"的后果是后续访问报"引用已失效"，而不是读到别人的数据。

### 7.5 根集合

1. **整个寄存器栈** `stack`。这是保守做法：已经退出的帧可能留下垃圾槽，把整段栈都当根只会少收，不会误收。
2. **字面量去重表 `interned`**（`HashMap<String, GcRef>`）。它的值指向字符串 arena —— 如果不当根，一个源码字面量被回收后，下次 `LoadConst` 命中缓存会拿到失效引用。这些字符串是编译期的固定集合，永久存活没有成本问题。

宿主句柄表还没实现（宿主借出的对象必须有 `Handle` 保活，见下一段），落地时同样要加进这里。

**宿主句柄**（M4）：Rust 侧借出对象必须通过 `Handle`（带 owner token），析构时登记回句柄表。**禁止**把裸 `GcRef` 长期存进 Rust 结构体 —— 标记-清除看不到它，下一轮就会当成垃圾收掉。

### 7.6 触发、阈值与安全点

* VM 维护 `alloc_since_gc`，每次分配 +1；到 `gc_threshold` 就设置 `gc_pending`。
* `gc_threshold` 初值 4096；每次回收后重设为 **总槽位数**（含空洞）与 4096 的较大者。

  用槽位数而不是存活数，是因为槽位表只增不减：一次峰值之后若只剩很少的活对象，按存活数定阈值会导致"每几千次分配就扫一遍巨大的位图"。按槽位数定，扫描成本就与分配次数成正比地摊平。

* **安全点：只在两条指令之间扫**。分配点是"对象已经进了 arena、引用还没写回栈槽"的半成品状态，在那里扫会把刚分配的对象当场判死。这个坑在实现时真的踩到了 —— 表现为后续访问报 `array 引用已失效`。所以 `tick()` 只置标志，主循环每轮开头检查。

  检查是每次指令一条 `load + test`，实测开销在基准噪声（±15%）内测不出来。

* `Vm::collect()` 是公开方法，宿主可以随时手动扫；测试靠它验证"扫过之后存活值仍然可访问"。

### 7.7 已知代价

1. **槽位表不收缩。** 一波峰值之后空洞会一直占着。要解决得让 `Arena` 能整体重排，而重排会让所有 `GcRef` 失效 —— 那就需要转发指针或停机语义，收益不抵复杂度。当前接受。
2. **保守标记整个栈。** 已退出帧的残留槽会让部分死对象多活一轮。
3. **全堆扫描，没有分代。** 每次回收都要走完所有槽位。堆很大且"新死对象集中在少数几个"时，分代会更优；但那需要写屏障，与 7.1 的理由冲突。等真的有长跑且堆上百万的场景再谈。
4. **`generation` 只有 8 位。** 同一个槽被复用 256 次之后，代际回绕，旧 `GcRef` 会重新"有效"。当前唯一的暴露面是保守标记留下的栈残留槽 —— 那只会让某个新对象被多保活一轮，不会读错数据。**宿主侧仍然禁止把裸 `GcRef` 存进 Rust 结构体**（§7.5），那条纪律是这个 8 位代际仍然够用的前提。

### 7.8 开关与 API

M3 只 expose 宿主侧方法：`Vm::collect()`、`Vm::heap_stats()`、`Vm::gc_runs()`。

脚本侧接口留到 M4，届时按下面收口：

```
gc.collect() -> int          // 回收轮数
gc.count() -> int            // 当前存活对象数
gc.disable() / gc.enable()
gc.set_threshold(n: int)
```

不做 `gc.freeze()` 与 `gc.is_tracked()`：前者是为分代设计的，后者是把实现细节漏给脚本。

---

## 8. 执行模型

### 8.1 形态

* **寄存器式解释器**，虚拟值栈，帧紧邻排列。
* 通用指令 + kind 分派，无 typed opcode。
* 性能靠 FFI 下沉与 v2 的 JIT，不靠指令特化。

### 8.2 指令编码

```
byte 0: op (u8)
byte 1: a  (u8)
byte 2: b  (u8)
byte 3: c  (u8)
byte 4..8: aux (u32, 小端)
```

* 定长 8 字节；槽号 u8，**单函数槽数上限 255**（超限报编译错误，不做 spill）。
* 未使用的操作数一律写 0（反汇编与 diff 依赖这个确定性）。

opcode 分区：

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
| `0xA0–0xFF` | 预留（JIT / 扩展） |

### 8.3 调用约定

```rust
pub struct Frame {
    pub func: FuncRef,
    pub base: u32,       // 本帧 r0 的绝对栈下标
    pub ret_ip: u32,     // 返回地址
    pub ret_slot: u32,   // 返回值写回的绝对槽位（Call 的 a）
    pub argc: u8,
    pub flags: u8,
}
```

调用步骤：

1. caller 把实参写到 `stack[callee.base + i]`（即下一帧的 r0 起）。
2. 发 `Call dst, argc, flags, func_idx`。
3. VM 按 `frame_slots` 扩容栈，**把 `argc..frame_slots` 全写成 `Value::None`**（不清则 GC 会扫到上一帧残留的 `GcRef`，把活对象判死或凭空复活），压帧，跳转。
4. `Return src` 把 `stack[base+src]` 复制到 `stack[ret_slot]`，弹帧。

要点：

* **参数个数编译期固定，类型动态**。类型检查放在**被调方入口**（一处覆盖所有调用点），调用点不检查。
* 单返回值；多值用 tuple。
* **无变参**：需要不定参数就显式传 `array` / `dict`。
* `frame_slots` = 该函数实际用到的最大槽号 + 1，**按需分配，不许固定上限**（固定 128 槽会让 500 层递归吃掉 1 MB）。

**内建函数的编码**：`Call` 的 `aux` 最高位为 1 表示"调内建"（低 31 位是编号，`print` = 0），为 0 时就是 `Unit::functions` 的下标。高位本来就空着（函数表不可能有 20 亿个函数），不需要再加一张间接表 —— 主循环里多一个 `aux & 0x8000_0000` 的判定就是全部代价。

"参数个数明确"买到三样：帧大小编译期可算、参数位置固定偏移、调用点纯算术定位下一帧。买不到的：不能单态化、不能内联、动态函数值的 `Call` 仍是间接调用。

### 8.4 寄存器分配

v1：**一个变量一个槽**；块作用域复用留到 M2.5。

* 实现 100 行以内；调试时槽号与源码变量一一对应。
* 代价：槽位浪费，最坏 2~3 倍。典型函数 25~40 槽（400~640 B），可接受。
* 寄存器分配做成**独立 pass**（输出"变量 → 槽号"映射表），将来换线性扫描只改这一个 pass。
* **M2 现状**：变量单调分配、临时值栈式归还（`free_to`），所以 `frame_slots` = 历史最高水位；块退出不回收变量槽。超出 255 槽直接报编译错误，而不是悄悄截断。

### 8.5 指令集（57 条，含 1 条保留）

约定：`a` 恒为写入目标（标注 "-" 除外）。

**常量与移动**

| op | 名称 | a | b | c | aux |
| --- | --- | --- | --- | --- | --- |
| `0x00` | `Nop` | - | - | - | - |
| `0x01` | `LoadConst` | dst | - | - | 常量索引 |
| `0x02` | `Move` | dst | src | - | - |
| `0x03` | `LoadNone` | dst | - | - | - |
| `0x04` | `LoadBool` | dst | imm | - | - |

**算术 / 位运算**

| op | 名称 | a | b | c | 说明 |
| --- | --- | --- | --- | --- | --- |
| `0x10` | `Add` | dst | lhs | rhs | 3×3 kind 分派 |
| `0x11` | `Sub` | dst | lhs | rhs | |
| `0x12` | `Mul` | dst | lhs | rhs | |
| `0x13` | `Div` | dst | lhs | rhs | int 截断；除零报错 |
| `0x14` | `Rem` | dst | lhs | rhs | 符号跟被除数 |
| `0x15` | `Neg` | dst | src | - | |
| `0x16` | `BitAnd` | dst | lhs | rhs | 仅 int |
| `0x17` | `BitOr` | dst | lhs | rhs | |
| `0x18` | `BitXor` | dst | lhs | rhs | |
| `0x19` | `Shl` | dst | lhs | rhs | 移位量 ≥64 得 0 |
| `0x1A` | `Shr` | dst | lhs | rhs | 算术右移 |

**比较 / 逻辑**

| op | 名称 | a | b | c | 说明 |
| --- | --- | --- | --- | --- | --- |
| `0x20` | `Eq` | dst | lhs | rhs | 结果 bool；int/float 跨类型先提升 |
| `0x21` | `Ne` | dst | lhs | rhs | |
| `0x22` | `Lt` | dst | lhs | rhs | 不可比类型报错 |
| `0x23` | `Le` | dst | lhs | rhs | |
| `0x24` | `Gt` | dst | lhs | rhs | |
| `0x25` | `Ge` | dst | lhs | rhs | |
| `0x26` | `Not` | dst | src | - | 仅 bool |

`&&` / `||` **不是指令**，编译成 `JumpIf` 分支，保证短路与副作用顺序。`==` 对 object/array/dict 比引用，不比结构。

**类型检查 / 转换**

| op | 名称 | a | b | aux | 说明 |
| --- | --- | --- | --- | --- | --- |
| `0x30` | `CheckType` | src | - | type_id | 不匹配抛 `TypeMismatch`；匹配无写入 |
| `0x31` | `CheckNotNone` | src | - | - | `None` 抛 `NullAccess` |
| `0x32` | `ToInt` | dst | src | - | 显式转换 |
| `0x33` | `ToFloat` | dst | src | - | 显式转换 |
| `0x34` | `ToString` | dst | src | - | 内建值直接转；对象打 `<类型#槽号>`（指令内不能调脚本 `fmt`，见 ADR-009） |
| `0x35` | `TypeOf` | dst | src | - | 写入 `Value::Type` |
| `0x36` | `IsType` | dst | src | type_id | 是那个类型写 `true`，否则 `false`，**不抛错**（`match` 解构用，ADR-010） |

`CheckType` 是入口检查，也是 `type_meta.checked_at` 指向的指令。`ToInt`/`ToFloat` 只在脚本写 `int(x)` 时生成，不隐式插入。

**控制流**

| op | 名称 | a | aux | 说明 |
| --- | --- | --- | --- | --- |
| `0x40` | `Jump` | - | rel | 相对偏移，单位=指令条数 |
| `0x41` | `JumpIf` | cond | rel | 只接受 bool，否则 `TypeMismatch` |
| `0x42` | `JumpIfNot` | cond | rel | |
| `0x43` | `Return` | src | - | |
| `0x44` | `ReturnNone` | - | - | 省一条 `LoadNone` |

`if` 只接受 `bool`，**不做 truthiness**：`if some_object` / `if 0` 都是类型错误。

**函数与调用**

| op | 名称 | a | b | c | aux |
| --- | --- | --- | --- | --- | --- |
| `0x50` | `Call` | dst | argc | flags | 函数索引 |
| `0x51` | `CallDyn` | dst | argc | 函数槽 | - |
| `0x52` | `Closure` | - | - | - | - （**保留**，v1 不实现） |

`flags`：`bit0` = 参数已打包为 array（变参，v1 不置位）。

**对象与字段**

| op | 名称 | a | b | aux | 说明 |
| --- | --- | --- | --- | --- | --- |
| `0x60` | `NewObject` | dst | - | descriptor 索引 | 字段区清零为 `None` |
| `0x61` | `InitField` | obj | val | 字段槽号 | **仅字面量构造** |
| `0x62` | `GetFieldDyn` | dst | obj | 字段名 | 运行时查 descriptor |
| `0x63` | `SetFieldDyn` | obj | val | 字段名 | |
| `0x64` | `CheckLayout` | obj | - | module_id | 热重载后校验，不符抛 `StaleObject` |

`InitField` 是唯一用静态槽号的地方，前提：类型由源码写死（`Circle { … }`），不是推断；且编译期强制 `NewObject` 与所有 `InitField` 在同一基本块内相邻，中间不许跳转或调用。否则每次 new 一个 4 字段对象要做 4 次字符串查表。

**数组 / 字典**

| op | 名称 | a | b | c | 说明 |
| --- | --- | --- | --- | --- | --- |
| `0x70` | `NewArray` | dst | cap | - | |
| `0x71` | `ArrayGet` | dst | arr | idx | 越界报错 |
| `0x72` | `ArraySet` | arr | idx | val | |
| `0x73` | `ArrayPush` | arr | val | - | |
| `0x74` | `ArrayLen` | dst | arr | - | |
| `0x75` | `NewDict` | dst | cap | - | |
| `0x76` | `DictGet` | dst | dict | key | 缺键返回 `None` |
| `0x77` | `DictSet` | dict | key | val | |
| `0x78` | `DictLen` | dst | dict | - | |

只有这 9 条走专用指令，其余（`pop` / `insert` / `keys` / `join` …）都是 descriptor 方法调用。

**模块与全局**

| op | 名称 | a | b | aux | 说明 |
| --- | --- | --- | --- | --- | --- |
| `0x80` | `LoadModule` | dst | - | module_id | 静态 `use` 路径 |
| `0x81` | `LoadGlobal` | dst | - | 扁平索引 | 快路径 |
| `0x82` | `StoreGlobal` | src | - | 扁平索引 | |
| `0x83` | `LoadMember` | dst | module | 符号名 | 动态 `load` 的慢路径 |

静态 `use` 编译期分配全程序唯一的扁平索引（`LoadGlobal`）；动态 `module.load` 拿到的句柄只能 `LoadMember` 两级查。

**杂项**

| op | 名称 | a | aux | 说明 |
| --- | --- | --- | --- | --- |
| `0x90` | `Panic` | msg | - | 抛 `UserError`，msg 必须是 string |
| `0x91` | `GcCheck` | - | 阈值 | 插在循环回边，计数归零触发 gen0 |

### 8.6 常量池与字符串池

```rust
pub enum Const {
    None, Bool(bool), Int(i64), Float(f64),
    Str(u32),   // 索引到 interned 字符串池
    Func(u32),  // 索引到函数表
    Type(u32),  // type_id
}
```

* **常量池不放堆对象**（array/dict/object/number）：常量表寿命长于任何 `Vm`，放对象就要跨 VM 追踪引用计数。
* 字符串独立池并 intern：`"hp"` 在字节码里出现几百次，去重后 `aux` 只是索引。
* 去重：`Float` 按 `to_bits()`（`0.0` 与 `-0.0` 视为不同，因为 `Div` 行为不同）；`Str` 按内容。

### 8.7 反汇编格式

```
func main () -> None  slots=6  params=0
  0000  LoadConst      r0  #0            ; line 2
  0001  LoadConst      r1  #1            ; line 2
  0002  Add            r2  r0  r1        ; line 2
  0003  GetFieldDyn    r3  r1  "hp"      ; line 3
  0004  JumpIfNot      r3  +3 (0007)     ; line 4
```

* 偏移 4 位十六进制；槽写 `rN`，常量写 `#N`，interned 字符串直接展开。
* 跳转同时给相对值与绝对偏移。
* `; line N` 只在行号变化时打印。

---

## 9. 错误模型

### 9.1 编译期

```rust
pub struct Diagnostic {
    pub severity: Severity,  // Error | Warning | Note
    pub message: String,
    pub span: Span,          // { start, end, line, col }
    pub notes: Vec<String>,
}
```

* 一次返回 `Vec<Diagnostic>`，**不 fail-fast**（rustc 风格）。
* 最低要求：定位到行，能打印源码行 + 波浪线。

### 9.2 运行时

```rust
pub struct RuaError {
    pub kind: ErrorKind,
    pub message: String,
    pub span: Span,
    pub trace: Vec<Frame>,   // 由内向外
}

pub enum ErrorKind {
    TypeMismatch, FieldNotFound, NullAccess, Arity,
    DivideByZero, IndexOutOfBounds, TraitNotImplemented,
    StaleObject, UserError, HostError, StepLimit, MemoryLimit,
}
```

* 未捕获错误从 `Vm::call` 以 `Result<Value, RuaError>` 返回宿主。
* **v1 无脚本侧 `try/catch`**：错误直接冒泡。`panic("msg")` 是唯一产生 `UserError` 的入口。
* 宿主 Rust panic：FFI 分发边界 `catch_unwind` 转 `HostError`；`panic = "abort"` 构建下直接 abort（文档声明）。

### 9.3 行号表

字节码携带 `Vec<(ip, line, col)>`，二分查找。指令本身不存行号。

---

## 10. 线程模型

三层，照抄 Rune：

| 层 | 形态 | 说明 |
| --- | --- | --- |
| 值 | `Rc` | 单线程内用，`Value` 因此 `!Send` |
| 编译产物 | `Arc<Unit>` | 多线程共享同一份指令，各线程各建 `Vm` |
| 跨线程值 | `Shared<T>` | `AtomicUsize` + Mutex |

* `Vm` 默认 `!Send`；`Vm::send()` 把在途执行体整体搬到另一线程。
* 编译一次、多线程多 `Vm` 复用同一 `Unit`。
* 后果：脚本内**没有共享可变全局**（要走 `Shared` 就有锁）；FFI 绑定函数跨线程的线程安全由绑定方自己保证；一个 `Vm` 同时只能在一个线程上跑。

---

## 11. 静态分析的边界与 JIT 路线

### 11.1 规则

**静态分析只产出诊断，不产出代码形态。**

| 撤销的优化 | 现状 |
| --- | --- |
| 静态已知类型走字段直接偏移 | 撤销，一律 `GetFieldDyn` |
| 静态可解析调用可内联 | 撤销，所有调用都是 `Call` |
| trait 方法编译期绑定 vtable 槽 | 收窄，一律运行时查 |
| 类型链式传播 | 保留，但只用于报错 |

保留的三件事（不属于"分析"）：常量折叠（只折字面量）、字面量定型（`1` 是 int）、编译期检查本身。

明面上的代价：字段访问多一次查表、trait 调用多一次数组查找、`a + b` 恒走 tag 分派。**这些是设计的一部分，不是待优化项**。

### 11.2 类型标注是 JIT 的输入

不用**推导**的类型，要用**声明**的类型：

| 级别 | 来源 | JIT 能否无条件信任 | guard |
| --- | --- | --- | --- |
| 1 | 字段类型（布局固定） | 能，编译期事实 | 零 |
| 2 | 参数 / 返回 / 局部标注（经检查点） | 能，仅检查点之后 | 零 |
| 3 | 未标注 | 不能，靠 profile 猜 | 有，可能 deopt |

`CheckType` 本来就是语义要求，JIT 白捡一个"已验证"的结论，不需要为优化加 guard。

带来的收益：消掉间接分支（不只是预测更准）、值可拆箱常驻寄存器、省掉 profile 冷启动、有签名才敢内联。

因此编译产物必须保留标注元数据：

```rust
pub struct SlotType {
    pub slot: u16,
    pub type_id: u32,
    pub nullable: bool,
    pub checked_at: u32,   // 哪条 ip 检查过；0 = 静态可证、未插检查
}
```

边界：标注只在**它写的地方**有效。`fn f(a)` 里 `a` 没标注，即便所有调用点都传 int，也不能当它是 int——那是被禁的跨函数推导。

**M2 实现**：`rua-analysis` 的 `TypeTable` 给出"函数 → 参数 / 局部变量 + 推导类型"，`rua-compile` 在分配完槽号后落成 `type_meta`。未标注变量也记（值来自推导，级别 3），只是编译期**不拿它报错** —— 这正是"记录"与"信任"的区别。

### 11.3 v1 必须为 JIT 留的两样东西

1. **类型反馈槽**：按 `ip` 索引的旁表 `Vec<ProfileSlot>`，记录算术的操作数 kind 组合、`Call` 的实际目标、`GetFieldDyn` 命中的槽号、数组/字典的元素 kind。v1 解释器写、不读。
2. **帧可 deopt**：帧内一切状态可物化（`ip` + 每个槽的 `Value` + `base`），不许"只存在于 Rust 栈上的临时值"。这也是"帧里不许有自引用指针"的第二个理由。

### 11.4 工程形态

| 层 | 内容 | 稳定性 |
| --- | --- | --- |
| 数据契约 | 字节码格式、profile 槽、type_meta、帧可 deopt 纪律 | 稳定、版本化、公开 |
| 后端 | `rua-jit` 独立 crate，实现 `JitBackend` | 窄接口，3~5 个方法 |

```rust
pub trait JitBackend {
    type Handle;
    fn compile(&self, func: &CompiledFunction, meta: &JitMeta) -> Result<Self::Handle, JitError>;
    fn invalidate(&self, handle: &Self::Handle);
    fn release(&self, handle: Self::Handle);
}
```

* **不做插件 API**：JIT 要看帧、寄存器、descriptor、vtable、GC，接口窄了什么也做不了，宽了等于交出全部内部实现。历史上第三方 JIT 都是 fork（LuaJIT 就是 fork）。
* `profile` / `type_meta` 收在 `feature = "jit-hooks"` 后，v1 默认关闭。
* **feature 不许改变语义**；且 feature 会改变产物形状，所以产物与缓存必须带 `format_version + feature_fingerprint`，否则跨构建加载会读到错位数据而不是报错。
* 后端优先 Cranelift，不自写汇编；可先做 baseline JIT（模板拼接）验证接口与 deopt。

---

## 12. 标准库

### 12.1 三条原则

1. **标准库没有特权**：与宿主绑定模块走同一条注册通道（编译期同样拿到签名与类型标签）。唯一例外是 `std.module`（要调编译器与注册表）。
2. **内建类型的方法挂在 descriptor 上**：`"abc".len()`、`arr.push(x)`，不占模块。模块只放自由函数。
3. **模块名点号**，`std` 只是默认搜索根。

### 12.2 分层

| 层 | 模块 | 归属 | v1 | 现状（ADR-037） |
| --- | --- | --- | --- | --- |
| L0 | `std.module` | VM 内建 | 做 | 未做（运行期动态加载已否决） |
| L0 | `std.gc` | VM 内建 | 做 | `use` 放行，符号未落地 |
| L0 | `std.reflect` | VM 内建 | 做 | 已做（4 个只读接口） |
| L1 | `std.result` | `.rua` 源码 | （后加） | 已做，恒在 |
| L1 | `std.math` | Rust 绑定 | 做 | 已做（**恒在**，无 feature，ADR-087 §6） |
| L1 | `std.string` | Rust 绑定 | （后加） | 已做（feature `string`，默认开） |
| L1 | `std.time` | Rust 绑定 | 做（最小） | 已做（feature `std-time`） |
| L2 | `std.io` | 宿主注入（Rust，feature `io`） | 后加 | 已做：默认关，CLI 打开；无 `remove` / `rename` |
| L2 | `std.log` / `std.net` / `std.fs` | 宿主注入 | 不做 | 不做；`use` 报"模块未找到" |
| 可选 | ~~`std.ffi`（ctypes）~~ | ~~Rust 绑定，默认关闭~~ 已废弃，见 ADR-077 | 不做 | — |

**`std` 只是搜索根，不是模块**：`use std;` 能过（放行），但 `use std::io;` 在
`std.io` 没编进来时**在 `use` 那一行报错**，不等到调用点。这条是 `no_std` 语义的
落地方式 —— "没有的能力"必须在编译期就看不见。

### 12.3 `std.module`

```
module.current() -> string
module.load(path) -> module?
module.unload(path) -> bool
module.reload(path) -> module?
module.list() -> { name: state }
```

**动态 `load` 拿不到静态类型**：返回句柄，只能 `m.get("sym")` 动态取。`use` 是编译期解析的，动态加载绕不开这条线，不假装它能享受类型检查。

### 12.4 `std.gc`

见 §7.6。

### 12.5 `std.reflect`

**语法用 `::`，和模块一致**：`use std::reflect;` 之后写 `reflect::name(t)`。不用点号，因为点号在 Rua 里是字段访问（`p.name`），让 `reflect` 看起来像个对象会掩盖"它是命名空间"这件事。

v1 只做 4 个，全部只读：

```
reflect::type_of(v) -> type          // 只支持对象；内建类型没有 descriptor
reflect::name(t) -> string           // 图编译下是 `模块::类型`
reflect::fields(t) -> [string]       // 只给名字，不造 { name, type } 对象
reflect::get(v, name) -> Value       // 缺字段 → None；v 不是对象 → 报错
```

配套的 `to_string(v)` 是裸名内建，和内建 `print` 共用一套渲染（都不调脚本 `fmt`；`print(obj)` 的 `fmt` 是编译期插进去的，见 ADR-009）。

四条边界，都是刻意的：

| 情况 | 行为 | 为什么 |
| --- | --- | --- |
| `type_of(42)` | 报错 | 内建类型没有 descriptor，给半个答案比拒绝更糟 |
| `get(p, "nmae")` | `None` | 和 `Dict` 缺键一致（§5.4），脚本能自己判 |
| `get(42, "x")` | 报错 | 类型 bug，藏成 `None` 就再也查不出来了 |
| `fields(t)` 返回名字数组 | 不给类型 | 造 `{name, type}` 要为每个字段分配对象，而 99% 的用途只要名字 |

**砍掉的**（早期设计里有，收口时去掉）：

| 接口 | 砍掉的理由 |
| --- | --- |
| `resolve(t, Trait)` | `Player::take` 本来就是函数值（`ExprKind::Path` 落到类型方法），编译期还检查过。反射版给的是运行期字典，更弱 |
| `set(v, name, val)` | 写不存在的字段必须报错（`struct` 没有 `Dict` 那种插入语义），而"按名字写字段"在主路径上没有真实需求 |
| `traits(t)` / `kind(t)` | `implements` 与 `name` 够用 |
| `methods(t)` | 调试用不上，`disasm` 更直接 |
| `size_of(t)` | 布局是编译期的，脚本拿到这个数没有决策可做 |

`implements(v, Trait)` 仍待做：它需要 trait 名能求值成 `Value::Type`，而 trait 目前只有 descriptor 里的 `TraitImpl` 记录，没有独立 type_id。排在 M4。

成本几乎为零：`FieldDesc` 本来就存字段名，`get` 就是一次线性扫 + 字符串比较（字段数个位数）。但它是**慢路径**，别放主循环 —— 和 §5.3 的判断一致：不为它加哈希缓存，因为个位数线性扫比哈希快。

### 12.6 `std.ffi`（ctypes，可选）

> ⚠️ **已废弃**（[ADR-077](Rua-ADR-077-删除运行期C-ABI.md)）：运行期 C ABI 整体删除，本节不实现。
> 脚本侧没有 `ffi.open` / `lib.get`；要接一个库，由宿主写 `extern "C"` 包装并注册函数。
> 下面保留的是当初的设计，作为历史。

```
ffi.open(path) -> lib?
lib.get(name, sig) -> fn        // sig: "int(int, float)"
```

* 全语言**唯一绕开类型检查的入口**。字面量签名解析失败 → 编译期报错；取符号失败 → `HostError`，不崩 VM。
* 禁止把 Rua 对象指针传给 C（无 C ABI 布局保证）。
* **默认关闭**，`allow_ffi(true)` 才开。

### 12.7 其余最小集

| 能力 | 落点 | 现状 |
| --- | --- | --- |
| `sqrt / pow / floor / ceil / round / abs / pi` | `std.math` | 已做 |
| `min / max` | `std.math` | 已做（ADR-038） |
| `split / join / trim / starts_with / ends_with / contains / index_of / replace / repeat / to_upper / to_lower` | `std.string` | 已做 |
| `int.parse(s)` / `float.parse(s)` | 当初想做成方法 | 落在 `std.string` 的 `parse_int` / `parse_float`（返回 `int?` / `float?`） |
| `to_string(v)` | 裸名内建 | 已做 |
| `push / pop / len / get / insert / remove / keys / values` | array / dict 的 descriptor 方法 | 部分（array 6 个、dict 4 个） |
| `time.now_ms()` / `time.monotonic_ms() -> int` | `std.time`（返回 int，不返回 struct，避免自举顺序问题） | 已做 |
| `io.read_text / write_text / append_text / exists / list_dir` | `std.io`（feature `io`，默认关） | 已做（ADR-038） |

字符串函数**两种形式都有**：自由函数（`string::split(s, ",")`）和方法（`s.split(",")`）。
§12.1 第 2 条说内建类型的方法挂在 descriptor 上 —— 字符串没有 descriptor，方法走
VM 的"内建类型方法注册表"，`rua-std` 把同一份实现挂两次（ADR-038）。array / dict 的
方法仍在 VM 里硬编码 `match`（主循环热路径，不加查表）。

`std.io` 是 `std` 里唯一默认关闭的模块：宿主开它等于明确授权脚本读写本机文件。
没有 `remove` / `rename` / `mkdir`，没有路径沙箱。

### 12.8 明确不做

| 能力 | 理由 |
| --- | --- |
| `asyncio` 式自带事件循环 | 宿主已有主循环，两套 loop 必冲突 |
| `std.crypto` | 密钥与随机种子属于宿主（存档回放要可复现） |
| 脚本侧线程 API | 线程归宿主 |
| 文件 / 网络 / 日志 | 脚本核心不假设有文件系统。`std.io` 是唯一例外，且默认关（ADR-038）；网络、日志仍然不做 |
| `io.remove` / `io.rename` / `io.mkdir` | 不可逆的破坏性操作，不该顺手进标准库 |

### 12.9 迭代器与异步

* 迭代器是**普通 trait**，不需要 generator：`trait Iterator { fn next() -> Value? }`，`None` 表示结束。`for x in it` 降糖成 `loop`。
* `async` / generator / `stream` 都依赖同一底层机制：**可挂起帧**。因此同批推迟到 v2。
* v1 的代价由一条纪律兜住：**帧必须可整体 memcpy**（连续、无自引用指针、spill 区独立）。满足这条，v2 加冻结只是把帧拷到堆。
* v2 的异步形态是 `Future` + 宿主驱动 executor（`Vm::poll`），模块叫 `std.task`，不叫 `asyncio`。

---

## 13. 里程碑

| 阶段 | 内容 | 验收 |
| --- | --- | --- |
| **M0** ✅ | `Value` + arena + `Rc` 对象头 + `ClassDescriptor` 最小版 | `size_of::<Value>() == 16`；对象可分配、可释放、refcount 归零 |
| **M1** ✅ | lexer + parser + 诊断 + 行号映射 | 能解析本文 §2.3 的示例并输出 AST；错误带行列；`rua check` 可用 |
| **M1.5** ✅ | 顶层符号收集 + impl/trait 一致性检查 | 重名、缺方法、多方法、参数个数不符都能报；外部 trait 放行 |
| **M2** ✅ | 模块图 + 类型推导 + codegen + VM | 模块图（含 SCC 环判定：声明环放行、初始化环报错）、`use` 名字解析（`::`、三种形态、可见性三来源）、`pub` 与模块级精确诊断、trait 实现静态检查（§3.6.1）、表达式级类型推导（含 `SlotType` 标注）、整数/浮点/字符串/数组、分支与循环、`match`、递归、`print` 全部跑通；`rua run` / `rua disasm` 可用 |
| **M2.5** 🔶 | 对象模型（descriptor / 字段 / 方法分派）+ 一等函数 + 错误栈 | struct 字面量、`obj.field`、显式 `self`、`x.method()` / `Type::f(x)`（✅）、静态与动态分派（✅）、`CallDyn` / 函数值（✅）、`reflect` 四件套 + `to_string`（✅）、**Dict（compact dict）+ Array 方法（✅）**、`?`（只管 None）/ `Result`（✅ ADR-007 → ADR-028 → ADR-029）、匿名函数 + 可调用对象（✅ ADR-008）、`Display` 接入（✅ ADR-009）、模式匹配解构 + or + guard（✅ ADR-010）；`reflect::implements`（待）；错误打在源码行 |
| **M3** | GC 标记-清除（§7）+ 行号定位 + 字符串单次分配 | 环能被回收；长跑脚本堆不涨；`rua bench` 守住 `number` 分支命中为 0 |
| **M4** | FFI 注册宏 + `Shared` + `Vm::send` + `std.module` + `std.gc` | 宿主用宏注册函数，脚本调用；热重载不崩 |

`rua bench` **已在 M2.5 落地**（早于 M3）：`rua bench <file.rua> [--n 次数] [--iters 轮数]`，
脚本约定 `fn main(n: int) -> int`，CLI 预热一轮后计时 N 轮，输出每轮耗时、
`Vm::steps()` 实测指令数、指令/秒、ns/指令。基准集在 `Rua/bench/`，含纯算术、
静态调用、方法调用、动态分派四条，README 里记着"这些数字不代表什么"。
release 构建下本机约 **5 ns/指令（200 M 指令/秒）**，详见 `Rua/bench/README.md`。

`number` 分支命中为 0 这条还没接进 bench：`Vm` 目前没有 per-kind 的计数器，
M3 加 GC 时一起加 `Value` 分支统计，那时才有自动化守护。

当前代码位置：workspace 在 `Rua/`；`rua check` / `run` / `disasm` / `bench` / `parse`；示例在 `Rua/examples/`（`hello.rua` 端到端可跑；`cross/` 跨模块联合编译；`objects/` 对象模型；`fnvalues.rua` 一等函数；`modules/`、`cycles/`、`use_rules/`、`bounds/` 是模块系统与 trait 约束的活文档，`modrs/`、`bad_*` 是故意报错的对照例）；基准在 `Rua/bench/`。

**M2 的已知代价**（都记在这里，不要以后当新发现）：

1. 槽位不复用：变量占一个槽到函数结束，临时值用栈式归还。`frame_slots` 是历史最高水位，最坏 2~3 倍 —— 换的是"槽号能对回源码变量"。
2. ~~字符串插值多次分配~~ **已解决（M3）**：`ConcatN` 指令 + `strings` 改 `String` arena，插值现在是单次分配。
3. **已回收（M3）**：标记-清除覆盖四个 arena，环也能收回。剩下的代价是槽位表不收缩（峰值被永久占住）与全堆扫描无分代，见 §7.7。
4. 跨模块**已联合编译**（`Compiler::compile_graph`），方法调用与函数值调用（`CallDyn` / `CallMethodDyn`）都已跟上 M2.5。

**跨模块编译的形态**（决定了以后加特性时不能乱动）：

| 决定 | 内容 |
| --- | --- |
| 编译粒度 | 整个模块图一次编成**一个** `Unit`，不是"每模块一个 Unit 再链接" |
| 函数命名 | `Function.name = 模块路径::函数名`（`math::twice`），只给人看 |
| 调用寻址 | `Call.aux` = `Unit` 函数数组的**全局下标**；VM 不认识模块 |
| 可见名 | 每模块编译时带一张"本模块 + `use` 引入的短名 → 全局下标"小表 |
| 限定调用 | `a::foo` 的前缀就是模块路径，查全程序 `(模块, 原名) → 下标` 表 |
| 环 | 环在函数表里天然可解：先分配全部下标，再逐个编译，互递归无需特殊处理 |

代价：`Unit` 不可按模块卸载（热重载要重建整个 Unit）。这个代价换的是"调用点零开销"，在 M4 做 `std.module` 时再谈增量方案。

**对象模型（M2.5 已落地部分）**

| 决定 | 内容 | 为什么 |
| --- | --- | --- |
| 类型描述谁建 | **编译期**建 `ClassDescriptor`，`Box::leak` 成 `&'static`，进程级 | descriptor 一旦被对象引用就不能失效，否则热重载后旧对象读错字段（§6.5） |
| 名字怎么进指令 | 编译期一张 `Names` 表驻留，指令里只放 `SymbolId` | `Instr` 是 8 字节定长，塞不下字符串也不该塞 |
| 字段怎么存 | 对象里 `Vec<Value>`，按 descriptor 顺序；取字段 = 在线性表里找 `SymbolId` | struct 字段个位数，线性扫比哈希快，还省一层间接 |
| 方法调用 | 接收者类型已知 → 静态 `Call` 全局下标；推不出 → `CallMethodDyn` 按名查 descriptor | 脚本里绝大多数方法调用编译期就定；只有数组元素、`Dynamic` 才需要运行期查 |
| 动态分派怎么找 | `descriptor.methods` 里同名且 `has_self` 的那条 | descriptor 装的是全部 impl 的方法，v1 不允许同名方法共存，按名字线性扫足够 |
| 接收者在哪 | `self` 是**显式第一个参数**，占槽 0，与 `Call` 窗口 `arg0` 对齐 | 方法调用与普通调用共用一条指令、一套约定；签名里能看出要不要接收者 |
| 没有 `self` 的 | 关联函数（`Circle::new(2.0)`），不是方法 | 构造函数不需要对象，硬塞 self 就得先造一个空壳 |
| 字段顺序 | 字面量里按源码顺序调 `InitField`，与 descriptor 顺序无关 | 构造完成前没人读它；放宽顺序就不用重排也不用量 |

**v1 明确不做**：`reflect::set` / `reflect::implements`、字段默认值、继承、`Display` 的格式化参数与插值接入。都是"有更好的替代路径"或"需要额外运行期结构"的，不是漏了。

**一等函数（M2.5 已落地）**

`let g = add;` 得到 `Value::Func(FuncRef)`；`g(1, 2)` 编成一条 `CallDyn`。

| 项 | 内容 |
| --- | --- |
| 指令 | `CallDyn a=dst, b=argc, c=被调值槽`；实参仍排 `dst+1..` |
| 压帧 | 与 `Call` 完全同一段代码 —— 动态只多"读一个槽取下标" |
| 静态优先 | 名字能解析到函数表就还是 `Call`，`CallDyn` 只留给真正的运行时值 |
| 检查 | 不是函数 → `TypeMismatch`；参数个数不符 → `Arity`，都在运行期 |
| 匿名函数 | **仍未接**。`|x| ...` 需要 `Closure` 指令与无捕获帧，排在 M3 前 |

为什么不做"函数类型检查"：`f: function` 只说"它是函数值"，`f: function(...)` 的形状只给人看（§3.7.1），`f: "..."` 什么都不知道。**调用时才知道对不对**，这与半强类型的方向一致：签名强，但类型链一断就放行。

---

## 14. 未定项

| # | 问题 | 影响 | 当前倾向 |
| --- | --- | --- | --- |
| 1 | `string` 表示：`Rc<str>` 不可变 vs COW 可变 | 拼接密集场景的性能 | `Rc<str>`，拼接走显式 `concat` |
| 2 | `async` / `await` 的**词法**是否 v1 就保留 | 只是两个关键字，成本极低 | 保留，parser 报 `not implemented` |
| 3 | `struct` 字段默认值语法 `r: float = 0.0` | 省掉大量工厂函数 | 先不做，等真实用例 |
| 4 | `for x in it` 的降糖形态（`Iterator::next` 调用 vs 专用指令） | 循环性能、语法耦合 | 用调用，不加 opcode |
| 5 | `match` 的编译形态（决策树 / 跳转表） | 编译复杂度 | 决策树，v1 不做跳转表 |
| 6 | 字符串插值 `"a{ x }b"` 的降糖 | 拼接性能 | 降糖成 `concat` 调用 |
| 7 | `Drop` 在哪条线程执行（`Vm::send` 交接时对象死亡） | 宿主资源释放的正确性 | 在**当前持有 Vm 的线程**执行 |
| 8 | 字节码序列化格式（给缓存与 AOT） | 启动速度 | v1 不做，内存里缓存即可 |

---

## 15. 术语表

| 术语 | 含义 |
| --- | --- |
| **kind** | `Value` 的粗粒度分类（u8），用于指令分派 |
| **type_id** | 堆对象具体类型的编号（u32），指向 `ClassDescriptor` |
| **descriptor** | 类型描述表：字段、方法、trait、GC 布局，进程级生命周期 |
| **GcRef** | arena 索引 + 代际位，值里代替裸指针 |
| **may_cycle** | 类型级标记：是否可能成环，决定是否进环检测链表 |
| **layout_hash** | 字段名 + 顺序 + 类型的哈希，热重载比形状用 |
| **checked_at** | 标注元数据里记录"哪条 ip 检查过该槽"，供 JIT 信任 |
| **可挂起帧** | 能整体冻结/恢复的栈帧，async 与 generator 的共同地基 |
| **扁平索引** | 全程序唯一的全局符号编号，静态 `use` 的快路径 |
| **声明 vs 推导** | 声明是源码写死的承诺（可用）；推导是编译器算出的结论（只用于报错） |

---

> 本文汇总 ADR-001 ~ ADR-005 的全部已定决策。ADR 保留推导过程与备选方案，冲突以本文为准。
