# ADR-025：静态能判死的 `as`、`match` 必须穷尽、`Option` 退役

状态：已采纳（2026-12）
修订：ADR-007（`Option`）、ADR-010（穷尽性）、ADR-012（`as` 的静态面）

## 1. 三件事的共同点

这三条都出自同一个判断：**静态检查已经知道答案的地方，不该把判断留到运行期。**

- `let n = 3; n as string` —— 静态知道 `n` 是 `int`，这个断言必错。
- `match n { 1 => .., 2 => .. }` —— 漏了其余取值，静默返回 `None`。
- `-> Option` + `Some(x)` —— 和 `-> any?` 直接写值表达的是同一件事，两套语法。

## 2. `as` 的静态面

`x as T` 在静态类型确定时只有两种结局：恒真或恒假。恒假必须编译期报。

| `x` 的静态状态 | 处理 |
| --- | --- |
| `any`（未知） | 放行 —— 这是 `as` 的正当用途 |
| 已知，与 `T` 相同 | 放行（冗余，将来 AOT 可删） |
| 已知，与 `T` 互斥 | **报错** `` `as` 一定失败：这个值的静态类型是 int，不是 string `` |

判据的细节：

- `Named` 之间用 `same_named` 比。`trait 对象 as 具体类型` 放行（静态说 `Shape`，
  值是 `Sq`，运行期能成立）。
- `as Trait` 另有专门诊断（trait 没有运行期身份），不在这里重复报。
- 内建之间不做数值提升：`3 as float` 报错 —— 运行期必失败，
  要转用 `to_float`。目标是 `number` 时放行（它就是 int/float 的并集）。
- `None as T?` 放行，`None as int` 报错。

## 3. `match` 必须穷尽

至少要有一个**不带 guard** 的兜底分支：

- `_ => ...`
- `v => ...`
- 不带常量的 struct 解构：`P { .. }`、`P { x, y }`

否则报 `` `match` 不穷尽：补一个 `_ => ...` 或 `v => ...` 兜住剩下的情况 ``。

这条不要求"知道类型的全部取值"（`int` 永远做不到），只要求"有个接住剩下的"。
所以它和"Rua 没有枚举"不冲突 —— ADR-010 §7 当年拒绝的是前者，不是后者。

顺带解决了类型问题：不穷尽时 `match` 的类型是 `T | None`，和"所有分支值类型一致"
自相矛盾；现在类型就是分支的公共类型。

## 4. `Option` 退役

`Option` 一直是 `T?` 的别名，`Some(x)` 一直是恒等函数。删掉：

- `Option` 不再是可写的类型名，写了报"没有 `Option` 类型"，提示 `T?` / `any?`。
- `Some` 从内建表删除，写了报"没有 `Some`：`Some(x)` 直接写 `x`"。
- `?` 的允许条件：返回 `Result`，或返回可空标注。
- 内建编号顺移（`ToIntVal` 8 / `ToFloatVal` 9 / `Implements` 10）。
  字节码不落盘，编号变化不需要兼容层。

分工因此变得干净：**`Result` 带错误原因，`T?` 只带"没有"**。

## 5. 与 AOT 的关系

前面讨论过"展开份数由 `match` 分支数决定"。这三条正好把那个前提坐实了：

- `match` 必须穷尽 → 分支集合是**有限且显式**的，AOT 能枚举完。
- `as` 在静态已知时只剩恒真（冗余）或恒假（已报错）→ AOT 只需要处理
  "从 `any` 收敛"这一种，不会遇到"静态说 A、运行时可能是 B"的第三种情况。
- `Option` 退役 → 可空只有 `T?` 一种表示，AOT 不用为两条路径各写一遍。

## 6. 测试

- `types.rs`：`as_to_impossible_builtin_is_reported`、`as_between_two_structs_is_reported`、
  `as_from_any_is_fine`、`as_trait_object_narrows_to_struct`、
  `match_must_be_exhaustive`、`struct_destructure_without_literals_counts_as_exhaustive`、
  `guarded_branch_alone_is_not_exhaustive`、`option_type_is_gone`、
  `nullable_any_is_the_option_replacement`、`none_merges_into_nullable`、
  `result_accepts_its_dict_payload`。
- `e2e.rs`：`as_number_rejects_string` 改成断言分析期报错；
  `try_operator_propagates_none` 改用 `-> any?`。
- 20 个示例全跑通（`match.rua` 的五个 `match` 原本就都有兜底）。
