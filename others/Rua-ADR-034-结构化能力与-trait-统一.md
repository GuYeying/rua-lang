# ADR-034：结构化能力与 trait 是同一件事的两种写法

- 状态：已采纳
- 日期：2026-12-05
- 影响范围：`rua-core`（`descriptor`）、`rua-analysis`、`rua-vm`（`has`）

## 背景

语言里"一个类型有某种能力"有两套账：

| 能力 | 语法怎么找它 | 以前 `has` 怎么认它 |
| --- | --- | --- |
| `+` `-` `*` `/` `%` | 方法名 `add` `sub` `mul` `div` `rem` | `impl Add for X` 的声明 |
| `==` / `<` | 方法名 `eq` / `cmp` | `impl Eq for X` 的声明 |
| `print(x)` | 方法名 `fmt` | `impl Display for X` 的声明 |
| `for x in it` | 方法名 `next` | `impl Iterator for X` 的声明 |

两套账各自自洽，合起来就出矛盾：

```rua
struct V { x: int }
impl V { fn add(self, o: V) -> V { V { x: self.x + o.x } } }

fn main() -> int {
    let v = V { x: 1 };
    let w = V { x: 2 };
    let s = v + w;              // 3，能算
    let same: V = v has Add;    // 旧版：`has` 断言失败
    s.x
}
```

`+` 说"能"，`has Add` 说"不能"，而这两句话说的是同一件事。

反方向也有：`impl Add for V { fn plus }` 声明了 trait，但 `v + w` 找不到 `add`，
运行期报"类型不匹配"——错误现场离 `impl` 那一行很远。这条已经在
`check_one_impl` 里补了完整性检查，现在报两条：

```
error: `impl Add for V` 缺少方法 `add`
error: `Add` 没有声明方法 `plus`
```

还有一处纯粹的登记遗漏：`Iterator` 在分析器的内建 trait 表里根本没有，
`impl Iterator for X` 直接报"trait 未定义"，`for` 因此只能用在数组上。

## 决定

**1. 能力的定义只有一份**，落在 `rua-core::descriptor`：

```rust
pub struct BuiltinTrait {
    pub name: &'static str,
    pub method: &'static str,
    pub arity: usize,
    pub ret: Option<&'static str>,
    pub syntactic: bool,   // 有语法结构会隐式调它
}
pub const BUILTIN_TRAITS: &[BuiltinTrait] = &[ /* 12 条 */ ];
pub fn builtin_trait(name: &str) -> Option<&'static BuiltinTrait>;
```

放在 `rua-core` 是因为依赖方向：`rua-analysis`（编译期认得哪些 trait 名）与
`rua-vm`（运行期判断有没有实现）都依赖 core，两者不能互相依赖。以前
analysis 有一份自己的表、vm 完全没有表，现在两处都读这一份。

**2. `has` 的判据 = 声明 ∪ 语法会调用的同名方法。**

`impl Add for V` 仍然算数（显式声明不失效）；没声明时，若该 trait 的
`syntactic` 为真、且类型的 `methods` 里有 `has_self` 的同名方法，也算数。

`syntactic` 为真的 9 条：`Display`(fmt)、`Add`/`Sub`/`Mul`/`Div`/`Rem`、
`Eq`(eq)、`Ord`(cmp)、`Iterator`(next)。

为假的 3 条：`Debug`(debug)、`Drop`(drop)、`Neg`(neg)。它们没有语法结构
隐式调用——没有 `print` 会去找 `debug`，`Drop` 更不执行（ADR-027 明确拒绝），
`-x` 只认 `int` / `float`、不查方法表。凭一个同名方法就说"它实现了 Drop"
是在说假话，断言应该拦住它。

**3. 方法名不匹配是编译错误**，两条一起报（缺哪个、多了哪个）。这条本来就
有，写进 ADR 是因为它现在是"双轨协议"的一部分：`impl Trait for X` 里的
方法名不再是自由命名，它就是语法将来会调的那个名字。

## 为什么不走"全按方法名"

那样 `has` 只需查方法表，`impl Trait for X` 就彻底退化成注释——包括
`Eq`/`Ord` 的返回类型契约（`eq` 必须给 `bool`、`cmp` 必须给 `int`）也一起
失效。而 `dyn` 模式若要落地，只能靠 trait 表：运行期需要一个"这个类型声称
实现了什么"的清单，方法名同名不同义（两个 `add` 一个加钱一个加时间）没法
区分。

所以方向是留着声明轨，让它和名字轨对同一批能力给出同一答案。

## 为什么不走"全按 trait"

`v + w` 就得先查 `impl Add for V` 的声明，再按声明里的方法名去派发。这会让
"我写了个 `add` 方法"和"`v + w` 能算"解耦——用户改个方法名，`+` 静默失效。
ADR-027 选的是按名字，本轮不改。

## 一个已知的窄缝

`has` 是**断言**不是查询：不匹配就 panic，匹配则把原值交回来（`let same: V = v has Add`）。
用户可见的 bool 查询（`reflect.implements`）在 ADR-027 删掉了，所以现在没有
"这个值实现了什么"的问答形式。要不要给一个，等有真实需求再说。

## 测试

- `has_accepts_a_method_only_implementation`：只写 `impl V { fn add }`，
  `v has Add` 通过，`v + w` 得 3
- `has_rejects_traits_no_syntax_would_call`：同类类型上 `v has Drop` 断言失败
- 既有的 `has_trait_returns_the_value`、`has_trait_rejects_other_type`、
  `has_trait_works_across_modules`、`for_uses_next_when_type_has_it` 全部仍绿

## 遗留

- `dyn` 尚未实现。真要做时，"实现了什么"只能信声明，届时 `has` 需要区分
  "能被 `dyn` 装"（必须声明）与"能被语法调用"（名字即可）。
- `for x in it` 对自定义类型目前**推进不了**：协议是 `fn next(self) -> T?`，
  而 Rua 不支持字段赋值（`assign_target` 只允许给变量赋值），`next` 里的
  `self.i += 1` 写不出来，于是每轮返回同一个值 → 死循环。这是值语义与
  `for` 协议的冲突，不在本轮范围，另案处理。
- `Debug` 有名字没有入口：没有任何语法会调 `debug`，`has Debug` 只能靠声明。
