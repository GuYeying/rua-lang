# ADR-022：重名的判定与命名空间

- 状态：已采纳（2026-12）
- 相关：ADR-021（类型名空间互斥）

## 1. 三个命名空间

Rua 没有显式的 `namespace` 关键字，但名字确实分住在三格：

| 空间 | 住着什么 | 用在哪 |
| --- | --- | --- |
| 类型 | `struct` / `enum` / `trait` / `type` 别名 / `use` 带入的类型名 | 类型注解、`as`、`has`、`impl` 的 target |
| 值 | `fn` / `let` / 参数 / 闭包参数 / `use` 带入的函数名 | 表达式 |
| 模块前缀 | `use a;` 绑定的 `a` | 路径前缀 `a::x` |

分空间的意义：`fn foo` 与 `struct foo` 可以共存，因为语法位置本身就能区分；
`use a;` 的 `a` 也不与函数/类型抢名字，它只能出现在路径首段。

## 2. 三类重名

- **冲突**：同一空间、同一作用域，两个不同实体争一个名字 → 必须报
- **遮蔽**：内层作用域覆盖外层 → 允许，规则静态可读
- **歧义**：一个名字指向多个实体、没有限定名可消解 → 报，或要求写全名

判定的原则只有一句：**一个名字在一个作用域、一个命名空间里只能绑定一个实体**。
跨模块允许同名，但引用必须能靠限定名唯一确定 —— 靠"末段名 + 某条隐式优先级"
消解歧义，等于把不确定性藏进实现。

## 3. 判定表

| 位置 | 处理 | 依据 |
| --- | --- | --- |
| `struct` × `struct` | 报 | ADR-021 |
| `struct` × `enum` / `trait` / `type` | 报 | ADR-021 |
| `type` × `type` | 报 | ADR-021 |
| struct 字段 × 字段 | 报 | 收集期 |
| enum 变体 × 变体 | 报 | 收集期 |
| trait 方法 × 方法 | 报 | 收集期 |
| 同一 `impl` 块内方法重名 | 报 | `check_duplicate_methods` |
| 同模块 `impl T for X` 写两次 | 报 | `collect_impl`（本 ADR） |
| `fn` × `fn` | 报 | 收集期 |
| 函数参数 × 参数 | 报 | `check_fn_body` |
| `use` 绑定名 × 本模块任一名字 | 报 | 本 ADR |
| `use` × `use`（同名不同源 / 同名同源） | 报 | 本 ADR |
| 变量 shadowing（同层 / 内层） | 允许 | 特性 |
| 变量 × 函数名 | 允许（局部遮蔽） | 值空间内，词法作用域 |
| `fn foo` × `struct foo` | 允许 | 两个空间 |
| `mod a { struct Point }` × 外层 `Point` | 允许（展平成 `a::Point`） | ADR-011 |
| 跨模块同名类型 | 允许，但**还区分不出** | 见 §6 |

## 4. `use` 的绑定名参与冲突检查

`use a::foo;` 的本质是**把 `foo` 搬进本模块的命名空间**，所以它和本地 `fn foo`
抢的是同一个位置。之前只查"对方模块里有没有这个名字"，没查"我这边有没有被占"。

后果不是"漏报"这么轻，而是 **analysis 和 emit 结论相反**：

```rua
// a.rua
pub fn foo() -> int { 1 }

// main.rua
use a::foo;
fn foo() -> int { 2 }
fn main() { print(foo()); }     // 实测输出 1
```

analysis 的 `Path` 分支先查局部变量、再查本地 `symbols.function(name)`，认定
`foo` 是本地函数，所以连诊断都不给；emit 的 `visible` 先插本地函数、再插
imports，后插覆盖前插，于是编成了 a 的 `foo`。两边各信一套优先级。

现在在收集完后统一查（`check_import_conflicts`），与源码顺序无关：

- 绑定名撞本模块的 `struct` / `enum` / `trait` / `type` / `fn` → 报
- 两个 `use` 绑定同一个名字 → 报（提示用 `as` 改名）

`binds_module` 的 `use a;` 不查：它住模块前缀空间，不与值/类型抢位置。

## 5. `impl` 重复

`collect_impl` 之前只 push，什么都不查。两个 `impl Add for Vec2` 都进表时：
`FnIndex.by_module` 的键是 `(模块, "Vec2::add")`，第二个覆盖第一个；
而 `descriptor.methods` 来自多值表，会有两条同名 `MethodDesc`，动态分派取第一条
—— 静态特化调第二个、动态分派调第一个。

现在 `collect_impl` 用**末段名**比较 `(trait, target)`，重复的报"重复定义"并
跳过登记（保留第一个），所以不会双报也不会级联。

用末段名而不是完整字符串：`mod a { impl P {} }` 展平后 target 是 `a::P`，
和 `impl P` 指的是同一个类型，比完整字符串会漏。

## 6. 已知偏差

> 1、2 两条已由 **ADR-023（类型身份带模块限定名）** 修掉，`3` 保留为
> "跨模块 `use` 只做本模块内冲突检查"的设计边界。

1. ~~跨模块同名类型区分不出~~ → ADR-023：`Ty::Named` 存全名，两个模块的
   `Vec2` 不再混为一谈；跨模块重复 `impl` 也一并拦下。
2. ~~`mod` 内引用优先本层类型做不到~~ → ADR-023：`mod a` 里写 `Point` 先按
   `a::Point`、`a`、模块顶层由内向外查，外层同名类型抢不走。
3. **`use` 冲突只在模块内查**。`use a::X;` 与 `use b::X;` 在同一个模块里报；
   不同模块各引各的不报 —— 那不是冲突，而是两个模块各自的选择。

## 7. 测试

- `rua-analysis/tests/analyze.rs`：`duplicate_trait_impl_reports_once`、
  `duplicate_method_in_one_impl_is_reported`、`type_namespace_is_shared`、
  `fn_and_type_names_spaces_are_separate`（29 条）
- `rua/tests/e2e.rs`：`use_binding_conflicts_with_local_name`（132 条）
