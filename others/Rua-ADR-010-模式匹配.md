# ADR-010：模式匹配（struct 解构 / or / guard）

- 状态：已实现
- 日期：2026-12-03
- 前置：ADR-004（调用约定）、ADR-006（descriptor）

## 1. 问题

`match` 原来只支持 `_`、字面量、绑定。三个缺口：

```rua
match p {
    Point { x, y } => ...    // 解构：不支持
}
match n {
    1 | 2 | 3 => ...         // or：不支持
}
match p {
    Point { x, .. } if x > 0 => ...   // guard：不支持
}
```

大写开头的 `Path` 模式还会直接报"需要对象模型（M3）"—— 但 Rua v1 **没有枚举**，这条永远不会成立。

用户的边界是："和 Rust 做等价支持，代价太大或者拖慢性能的可以不要。"

## 2. 决策

| 能力 | 做不做 | 理由 |
|---|---|---|
| struct 解构 `P { x, y }` | ✅ 做 | 对象模型已有 descriptor + `GetFieldDyn`，只差一个"类型判定" |
| 嵌套解构 `A { b: B { x } }` | ✅ 做 | 递归调自己，零额外机制 |
| `..` 忽略剩余字段 | ✅ 做 | 只影响语法和"要不要校验字段列表"，不影响字节码 |
| 简写 `P { x }` = `P { x: x }` | ✅ 做 | 和 Rust 一致，实现是一个 `Option<Pattern>` |
| or 模式 `A \| B` | ✅ 做 | 跳转表，不需要新指令 |
| guard `pat if cond` | ✅ 做 | 匹配后一条 `JumpIfNot` |
| 枚举变体 `Some(x)` | ❌ 不做 | Rua 没有枚举；`Path` 模式改为编译期明确报错 |
| or 里绑定变量 | ❌ 拒绝 | `A(x) \| B(x)` 两边的槽对不上，Rust 也是所有分支必须绑同名同类型；Rua 不做这层校验，直接禁止 |
| 范围模式 `1..=5` | ❌ 不做 | 两条比较指令的事，写成 guard 更清楚：`v if v >= 1 && v <= 5` |
| `@` 绑定 `x @ 1..=5` | ❌ 不做 | 依赖范围模式 |
| 切片模式 `[a, b]` | ❌ 不做 | 需要长度判定 + 逐下标读，维护量超过收益（字典/数组本来就有 `len`） |
| `ref` / `mut` 绑定 | ❌ 不做 | Rua 没有引用 |
| 穷尽性检查 | ❌ 不做 | 半强类型一贯口径：不匹配就落到 `LoadNone` 返回 `None` |

## 3. 语法

```rua
struct Point { x: int, y: int }
struct Wrap  { inner: Point, tag: string }

match p {
    Point { x: 0, y: 0 } => "origin",     // 字段写常量
    Point { x: 0, .. }    => "y axis",    // `..` 忽略其余
    Point { x, y }        => "other",     // 简写绑定
}

match w {
    Wrap { inner: Point { v } } => v,      // 嵌套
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

`match` 仍然**必须写全大括号**、分支之间用逗号，和原来一致。

## 4. 新增一条指令：`IsType`

```
IsType  a=dst(bool), b=src, aux=type_id
```

为什么不能用现有的 `CheckType`：`CheckType` 不匹配就抛 `TypeMismatch`，而模式匹配需要"不命中就静默跳到下一个分支"。语义相反，不能复用。

为什么不能用 `TypeOf` + `Eq`：`TypeOf` 至今没实现（反射走的是内建函数），而且要多两条指令（`LoadConst Const::Type` + `Eq`），还要求 `Eq` 支持 `Type` 值。一条新指令更省。

**实现注意**：`IsType` 的 handler 一开始直接写在主循环里，9 行，`01_int` 从 **35 ms 涨到 45 ms**（+29%）。抽成 `#[inline(never)] fn op_is_type` 后回到 **33.9–35.5 ms / 4.8–5.1 ns**。这是 M3.6 规则的第二次实证 —— 哪怕这条指令在 `01_int` 里一次都不执行。

## 5. 编译形态

`Point { x: 0, y: 0 }` 编译成：

```
IsType      t  s  type_id:3       ; 是 Point 吗
JumpIfNot   t  -> 下一个分支
LoadConst   c  #0                 ; 0
Eq          r  s  c
JumpIfNot   r  -> 下一个分支
LoadConst   c  #0
Eq          r  s  c
JumpIfNot   r  -> 下一个分支
... 绑定 / body
```

`P { x }` 的绑定是 `GetFieldDyn fv, s, "x"` + `Move slot, fv` + `bind("x", slot)`。

`A | B` 编译成：

```
  <A 的测试>
  Jump -> body          ; 命中
  <B 的测试>             ; A 的失败跳转补到这里
  JumpIfNot -> 下一个分支 ; B 也失败
body:
```

**关键设计**：`pat_test` 不自己 patch 失败跳转，而是把跳转**追加到一个 `misses` 列表**交给调用方。因为 `Or` 需要"某个分支命中就跳过其余分支"，只有外层知道"失败"该落到哪。这是整个实现里唯一需要想清楚的地方。

## 6. 编译期检查（都是硬错误）

| 情况 | 错误 |
|---|---|
| `P { z }` 字段不存在 | `` 类型 `P` 没有字段 `z` `` —— 靠 `descriptor.fields` 查 |
| `P { ... }` 类型不存在 | `` 解构模式里的 `P` 不是已知类型 `` |
| `a \| 2`（or 里有绑定） | `` `A \| B` 模式里不能绑定变量 `` |
| `P`（裸类型名） | `` `P` 不能作为模式：Rua 没有枚举 `` |

字段名检查放在编译期而不是靠 `GetFieldDyn` 运行期报错 —— 解构里字段名写错是最容易犯的错，不能等到跑起来。

## 7. 穷尽性（ADR-025 修订）

**原文：不做穷尽性检查。** 当时理由是 Rua 没有枚举，`int` / `string` 的穷尽性没法
检查，只对 struct 做会变成两套规则。这个理由只对"完全穷尽"成立，对"必须有个兜底"
不成立 —— 后者不需要知道类型的全部取值。

现在的规则：**至少有一个不带 guard 的兜底分支**，`_`、`v`、或不带常量的 struct
解构都算。没有就报错：

```rua
match n { 1 => "one" }    // error: `match` 不穷尽：补一个 `_ => ...` 或 `v => ...`
```

```rua
match n { 1 => "one", _ => "other" }    // 可以
match p { P { x, y } => x + y }         // 可以：解构里没写常量就等于全收
```

理由：漏一个分支是真 bug，而且 `match` 的类型会变成 `T | None`，和"所有分支值类型
一致"自相矛盾。静默吞成 `None` 往往要在几行之后别处才炸，报错点离原因太远。

代价：只关心部分取值时也得写一行 `_ => None`。这和 `if` 不写 `else` 就返回 `None`
是同一个动作，只是显式。

## 8. 性能

`01_int`（不含任何 match）：**4.8–5.1 ns/指令**，字节码未变（循环体 7 条）。

解构本身的成本：每个 arm 一次 `IsType`（对象且类型对时是一次指针比较 + `u32` 比较），每个字段一次 `GetFieldDyn`（按 symbol 线性扫字段，字段少，可接受）。

or 模式编译成 N 段测试 + N-1 条 `Jump`，命中第 k 个分支要走 k 次测试。分支数 3–5 时完全没问题；分支多了应该用字典分派，那是另一件事。

## 9. 验收

1. `P { x, y }` 能绑定两个字段。
2. `P { x: 0, .. }` 字面量字段 + 忽略剩余。
3. 嵌套 `Out { inner: In { v } }` 能取到 `v`。
4. `1 | 2 | 3` 三个值都命中同一分支。
5. `v if v > 90` 按 guard 结果分流。
6. 解构 + guard 组合（`P { x, .. } if x > 5`）。
7. or 里绑定 → 编译错误。
8. 字段名写错 → 编译错误。
9. 裸类型名 → 编译错误。
10. `01_int` 保持 5 ns 量级。

全部实测通过，`cargo test --workspace` = **214 passed / 0 failed**（e2e 68 条，其中 9 条是这次新增）。
